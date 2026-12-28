//! The provider services the daemon holds a connection to, known by the process serving each. A
//! provider service the person runs themselves sits outside the daemon's tree, so a command an
//! agent runs on it is known only as that process's descendant; a caller descending from any of
//! them is refused as one the daemon started is.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::sync::{Arc, LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_platforms::{PinnedProcess, PinnedUnixDomainStream, ProcessRecord, UnixDomainStream};
use sidekicks_std::mutex_lock::lock;

// An id is enough to refuse a possible agent. Only a peer pinned at the dial can vouch for a hook.
type HeldServices = Arc<Mutex<HashMap<u32, Serving>>>;

struct Serving {
    provider: ProviderId,
    connections: Vec<Arc<ServicePeer>>,
}

/// One dial's identity on the private service and hook channels. A reconnect mints another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderServiceConnectionId(UuidTextForm);

/// The expected listener for one provider dial. Launches carry a local pin on the
/// serving machine and an opaque launch key across the private distribution channel.
#[derive(Clone, Serialize, Deserialize)]
pub enum ServiceDial<Owner> {
    /// A new child. Only this dial waits for a listener.
    Start(Owner),
    /// Reconnect to the launched or re-pinned process.
    Rejoin(Owner),
    /// Open another connection to this exact held peer.
    Additional(ProviderServiceConnectionId),
    /// Join the user's listener without claiming ownership of its process.
    Personal,
}

impl<Owner> ServiceDial<Owner> {
    /// Only a fresh launch may still be preparing its socket.
    pub fn waits_for_listener(&self) -> bool {
        matches!(self, Self::Start(_))
    }

    /// Translates a launch identity for this transport, failing if its place changed.
    pub fn try_map_owner<T, E>(
        self,
        resolve: impl FnOnce(Owner) -> Result<T, E>,
    ) -> Result<ServiceDial<T>, E> {
        Ok(match self {
            Self::Start(owner) => ServiceDial::Start(resolve(owner)?),
            Self::Rejoin(owner) => ServiceDial::Rejoin(resolve(owner)?),
            Self::Additional(id) => ServiceDial::Additional(id),
            Self::Personal => ServiceDial::Personal,
        })
    }
}

/// The connections verified against the pinned caller's service. A driver must match a live
/// connection in this set before handling a command. Only the host supplies a guest's place.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHookOrigin {
    provider: ProviderId,
    connections: Vec<ProviderServiceConnectionId>,
    /// The host supplies the guest's distribution independently of the hook payload.
    #[serde(skip)]
    pub(crate) place: Option<WslPlace>,
}

impl ProviderHookOrigin {
    /// The local process table identified these connections.
    pub(crate) fn native(
        provider: ProviderId,
        connections: Vec<ProviderServiceConnectionId>,
    ) -> Self {
        Self {
            provider,
            connections,
            place: None,
        }
    }

    /// The driver whose service spawned the hook.
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Whether the command came from this service connection in its own place.
    pub fn contains(&self, place: Option<&WslPlace>, id: ProviderServiceConnectionId) -> bool {
        self.place.as_ref() == place && self.connections.contains(&id)
    }
}

/// The pin from one socket and the identity it reported at connection time.
pub(super) struct ServicePeer {
    id: ProviderServiceConnectionId,
    process: PinnedProcess,
    record: ProcessRecord,
}

impl ServicePeer {
    /// Reads the pinned peer on the blocking pool. A closed or unreadable
    /// listener cannot become a service, even for a personal connection.
    pub(super) fn read(process: PinnedProcess) -> Result<Self, HoldServingError> {
        let record = process
            .record()
            .map_err(HoldServingError::Read)?
            .ok_or(HoldServingError::PeerClosed)?;
        Ok(Self {
            id: ProviderServiceConnectionId(mint_uuid_v7().into()),
            process,
            record,
        })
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
    /// The expected process ended, changed or could not be verified.
    #[error("the socket does not belong to the expected provider service")]
    WrongListener,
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
    /// Holds the dial's original peer until the returned hold drops. The record read runs
    /// on the blocking pool. Refuses a dial whose peer ended before it could be pinned.
    pub async fn hold_serving(
        &self,
        provider: ProviderId,
        connection: Option<PinnedUnixDomainStream>,
        dial: ServiceDial<PinnedProcess>,
    ) -> Result<(UnixDomainStream, ProviderServiceHold), HoldServingError> {
        let (stream, process) = connection.ok_or(HoldServingError::PeerClosed)?.into_parts();
        let (expected, previous) = match dial {
            ServiceDial::Start(owner) | ServiceDial::Rejoin(owner) => (Some(owner), None),
            ServiceDial::Additional(id) => {
                let holds = lock(&self.holds);
                let original = holds
                    .get(&process.id())
                    .filter(|serving| serving.provider == provider)
                    .and_then(|serving| serving.connections.iter().find(|peer| peer.id == id))
                    .ok_or(HoldServingError::WrongListener)?;
                (Some(original.process.clone()), Some(Arc::clone(original)))
            }
            ServiceDial::Personal => (None, None),
        };
        let peer = tokio::task::spawn_blocking(move || {
            let peer = ServicePeer::read(process)?;
            if let Some(expected) = expected {
                let record = expected.record().map_err(HoldServingError::Read)?;
                let same = record.is_some_and(|owner| owner.same_process(&peer.record));
                if !same {
                    return Err(HoldServingError::WrongListener);
                }
            }
            Ok(peer)
        })
        .await
        .map_err(|error| HoldServingError::Read(io::Error::other(error)))??;
        Ok((stream, self.hold(provider, peer, previous.as_ref())?))
    }

    /// Registers this socket's peer until its hold drops. Refuses conflicting
    /// providers or a second dial whose original registration has expired.
    pub(super) fn hold(
        &self,
        provider: ProviderId,
        peer: ServicePeer,
        previous: Option<&Arc<ServicePeer>>,
    ) -> Result<ProviderServiceHold, HoldServingError> {
        let peer = Arc::new(peer);
        let mut holds = lock(&self.holds);
        // The blocking read kept the original pin alive. Check its registration
        // under the same lock as insertion so no caller can see an unverified dial.
        if let Some(previous) = previous {
            let still_held = holds.get(&peer.process.id()).is_some_and(|serving| {
                serving
                    .connections
                    .iter()
                    .any(|held| Arc::ptr_eq(held, previous))
            });
            if !still_held || previous.record != peer.record {
                return Err(HoldServingError::WrongListener);
            }
        }
        let serving = match holds.entry(peer.process.id()) {
            Entry::Occupied(entry) => {
                if entry.get().provider != provider {
                    return Err(HoldServingError::WrongProvider);
                }
                entry.into_mut()
            }
            Entry::Vacant(entry) => entry.insert(Serving {
                provider,
                connections: Vec::new(),
            }),
        };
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

    /// Whether any held connection restricts this process id.
    pub(super) fn has(&self, process_id: u32) -> bool {
        lock(&self.holds).contains_key(&process_id)
    }

    /// Whether the daemon holds a connection to any provider service now.
    pub(super) fn is_holding_any(&self) -> bool {
        !lock(&self.holds).is_empty()
    }
}

impl HookService<'_> {
    /// Includes a connection only if its original pin and the pinned ancestor
    /// both still report its full record. A failed identity read cannot grant access.
    pub(super) async fn verified_origin(self) -> io::Result<Option<ProviderHookOrigin>> {
        let Self {
            services,
            peers,
            ancestor,
        } = self;
        let id = ancestor.id();
        // Read pins outside the lock. A snapshot keeps pins alive, never their registrations.
        let verified = tokio::task::spawn_blocking(move || {
            let mut verified = Vec::new();
            if let Some(record) = ancestor.record()? {
                for peer in peers {
                    if peer.record == record && peer.process.record()?.as_ref() == Some(&record) {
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
        let connections: Vec<_> = serving
            .connections
            .iter()
            .filter(|held| verified.iter().any(|peer| Arc::ptr_eq(peer, held)))
            .map(|held| held.id)
            .collect();
        Ok((!connections.is_empty())
            .then(|| ProviderHookOrigin::native(serving.provider.clone(), connections)))
    }
}

impl ProviderServiceHold {
    /// Identifies this connection independently of process and thread IDs.
    pub fn id(&self) -> ProviderServiceConnectionId {
        self.peer.id
    }

    /// The stable record of the process identified at connection time.
    pub fn serving_process(&self) -> &ProcessRecord {
        &self.peer.record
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
