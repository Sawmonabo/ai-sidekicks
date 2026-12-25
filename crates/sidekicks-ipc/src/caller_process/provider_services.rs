//! The provider services the daemon holds a connection to, known by the process serving each. A
//! provider service the person runs themselves sits outside the daemon's tree, so a command an
//! agent runs on it is known only as that process's descendant; a caller descending from any of
//! them is refused as one the daemon started is.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, LazyLock, Mutex};

use sidekicks_platforms::{
    PinnedProcess, ProcessRecord, UnixDomainStream, unix_domain_peer_process,
};
use sidekicks_std::mutex_lock::lock;

// An id is enough to refuse a possible agent. Only a peer pinned at the dial can vouch for a hook.
type HeldServices = Arc<Mutex<HashMap<u32, Serving>>>;

struct Serving {
    provider: &'static str,
    connections: Vec<Arc<ServicePeer>>,
}

/// The pin from one socket and the identity it reported at connection time.
pub(super) struct ServicePeer {
    process: PinnedProcess,
    record: Option<ProcessRecord>,
}

impl ServicePeer {
    /// Reads the pinned peer on the blocking pool. A missing or unreadable record still
    /// restricts descendants but cannot authorize a hook or identify a reconnect.
    pub(super) fn read(process: PinnedProcess) -> Self {
        let record = process.record().unwrap_or_default();
        Self { process, record }
    }
}

/// Why the process serving a provider service connection could not be held.
#[derive(Debug, thiserror::Error)]
pub enum HoldServingError {
    /// The service closed its end before its process was read.
    #[error("the provider service closed its connection before its process was read")]
    PeerClosed,
    /// The same process is already held as another provider's service.
    #[error("the provider service is registered to another provider")]
    WrongProvider,
    /// The system could not name the process at the other end.
    #[error("the provider service's process could not be read")]
    Read(#[source] io::Error),
}

/// The processes serving the provider service connections the daemon holds now.
#[derive(Default)]
pub struct ProviderServiceProcesses {
    holds: HeldServices,
}

/// One held connection's serving process, counted until this drops.
#[must_use = "the process is held only while the hold lives"]
pub struct ProviderServiceHold {
    holds: HeldServices,
    peer: Arc<ServicePeer>,
}

/// The candidate ancestor and peers registered before the hook's program checks.
pub(super) struct HookService<'a> {
    services: &'a ProviderServiceProcesses,
    peers: Vec<Arc<ServicePeer>>,
    /// The service reached through the caller's pinned parents.
    pub(super) ancestor: PinnedProcess,
}

/// The guest process's service connections, shared by guest provider sockets and local listeners.
pub fn guest_services() -> &'static Arc<ProviderServiceProcesses> {
    static SERVICES: LazyLock<Arc<ProviderServiceProcesses>> = LazyLock::new(Arc::default);
    &SERVICES
}

impl ProviderServiceProcesses {
    /// Holds the process serving the dialed `stream` until the returned hold drops, handing the
    /// stream back beside it, with the process's record where the system reads one. The system
    /// names the process from the socket, a read that can touch the process table, so it runs on
    /// the blocking pool. An error when the system cannot name the process, the service having
    /// closed its end included.
    pub async fn hold_serving(
        &self,
        provider: &'static str,
        stream: UnixDomainStream,
    ) -> Result<(UnixDomainStream, ProviderServiceHold), HoldServingError> {
        let (stream, read) = tokio::task::spawn_blocking(move || {
            let read = unix_domain_peer_process(&stream).map(|peer| peer.map(ServicePeer::read));
            (stream, read)
        })
        .await
        .map_err(|join_error| HoldServingError::Read(io::Error::other(join_error)))?;
        let peer = read
            .map_err(HoldServingError::Read)?
            .ok_or(HoldServingError::PeerClosed)?;
        Ok((stream, self.hold(provider, peer)?))
    }

    /// Registers this socket's peer until its hold drops. Refuses conflicting providers.
    pub(super) fn hold(
        &self,
        provider: &'static str,
        peer: ServicePeer,
    ) -> Result<ProviderServiceHold, HoldServingError> {
        let peer = Arc::new(peer);
        let mut holds = lock(&self.holds);
        let serving = holds.entry(peer.process.id()).or_insert(Serving {
            provider,
            connections: Vec::new(),
        });
        if serving.provider != provider {
            return Err(HoldServingError::WrongProvider);
        }
        serving.connections.push(Arc::clone(&peer));
        Ok(ProviderServiceHold {
            holds: Arc::clone(&self.holds),
            peer,
        })
    }

    /// Collects the connections that might vouch for this ancestor. Only verification of a
    /// still-registered peer can grant access.
    pub(super) fn hook_service(&self, ancestor: &PinnedProcess) -> Option<HookService<'_>> {
        let holds = lock(&self.holds);
        let serving = holds.get(&ancestor.id())?;
        Some(HookService {
            services: self,
            peers: serving.connections.clone(),
            ancestor: ancestor.clone(),
        })
    }

    /// Whether this id is restricted, including connections without a readable peer record.
    pub(super) fn has(&self, process_id: u32) -> bool {
        lock(&self.holds).contains_key(&process_id)
    }

    /// Whether the daemon holds a connection to any provider service now.
    pub(super) fn is_holding_any(&self) -> bool {
        !lock(&self.holds).is_empty()
    }
}

impl HookService<'_> {
    /// Returns the driver only if an open connection's original pin and the pinned ancestor
    /// both still report its full record. A failed identity read cannot grant access.
    pub(super) async fn verified_provider(self) -> io::Result<Option<&'static str>> {
        let Self {
            services,
            peers,
            ancestor,
        } = self;
        if peers.iter().all(|peer| peer.record.is_none()) {
            return Ok(None);
        }
        let id = ancestor.id();
        // Read pins outside the lock. A snapshot keeps pins alive, never their registrations.
        let verified = tokio::task::spawn_blocking(move || {
            let mut verified = Vec::new();
            if let Some(record) = ancestor.record()? {
                for peer in peers {
                    if peer.record.as_ref() == Some(&record)
                        && peer.process.record()?.as_ref() == Some(&record)
                    {
                        verified.push(peer);
                    }
                }
            }
            Ok::<_, io::Error>(verified)
        })
        .await
        .map_err(io::Error::other)??;
        let holds = lock(&services.holds);
        let Some(serving) = holds.get(&id) else {
            return Ok(None);
        };
        let still_held = serving
            .connections
            .iter()
            .any(|held| verified.iter().any(|peer| Arc::ptr_eq(peer, held)));
        Ok(still_held.then_some(serving.provider))
    }
}

impl ProviderServiceHold {
    /// The serving process's record: its id with its start, so a later dial tells the same
    /// process from a new one; `None` where the system could not read it.
    pub fn serving_process(&self) -> Option<&ProcessRecord> {
        self.peer.record.as_ref()
    }
}

impl Drop for ProviderServiceHold {
    fn drop(&mut self) {
        let mut holds = lock(&self.holds);
        let id = self.peer.process.id();
        let serving = holds
            .get_mut(&id)
            .expect("a hold's process stays counted until the hold drops");
        serving
            .connections
            .retain(|peer| !Arc::ptr_eq(peer, &self.peer));
        if serving.connections.is_empty() {
            holds.remove(&id);
        }
    }
}
