//! One set of counters for each live link in this grant. Read the current name from the chain,
//! so a rename leaves the connection and its counters in place.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::channel::direct_path::ChannelPath;
use sidekicks_contracts::daemon::status::DaemonRelayDevice;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use crate::hosted_account::RemoteGrant;
use crate::remote::channel::Peer;

/// Connection statistics shared by the relay and the status reader for one signed-in grant.
#[derive(Default)]
pub(crate) struct RelayDevices {
    devices: Mutex<HashMap<PeerId, Device>>,
}

struct Device {
    peer: Peer,
    counts: Arc<Mutex<Counts>>,
}

#[derive(Default)]
struct Counts {
    connected: bool,
    path: Option<watch::Receiver<ChannelPath>>,
    last_out: Option<Instant>,
    last_in: Option<Instant>,
    connections: u64,
    rejected: u64,
}

pub(super) struct Connection(Arc<Mutex<Counts>>);

#[derive(Clone)]
pub(super) struct Activity(Arc<Mutex<Counts>>);

pub(super) struct Showing(Arc<Mutex<Counts>>);

impl RemoteGrant {
    /// Current trusted remote participants, even between relay connections.
    pub(crate) fn relay_devices(&self) -> Vec<DaemonRelayDevice> {
        let peers = self.peers().borrow().clone();
        let mut rows = self
            .relay_devices
            .snapshot(&peers, &self.identity.machine_id);
        rows.sort_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
        rows
    }
}

impl RelayDevices {
    /// A live authenticated gateway may already be direct while the relay is away.
    /// A relay route alone cannot speak for the device before authentication.
    pub(crate) fn has_gateway(&self, peer: &PeerId) -> bool {
        lock(&self.devices)
            .get(peer)
            .is_some_and(|device| lock(&device.counts).path.is_some())
    }

    pub(super) fn retain(&self, peers: &HashMap<PeerId, Peer>) {
        lock(&self.devices).retain(|_, device| device.peer.authorized(peers));
    }

    // The previous route is retired before a replacement opens.
    pub(super) fn open(&self, peer: &Peer) -> Connection {
        let mut devices = lock(&self.devices);
        let device = devices.entry(peer.id().clone()).or_insert_with(|| Device {
            peer: peer.clone(),
            counts: Arc::default(),
        });
        let mut counts = lock(&device.counts);
        counts.connected = true;
        counts.connections = counts.connections.saturating_add(1);
        Connection(Arc::clone(&device.counts))
    }

    fn snapshot(&self, peers: &HashMap<PeerId, Peer>, local: &MachineId) -> Vec<DaemonRelayDevice> {
        let devices = lock(&self.devices);
        peers
            .iter()
            .filter_map(|(id, peer)| {
                if matches!(id, PeerId::Machine { machine_id } if machine_id == local) {
                    return None;
                }
                let device = devices
                    .get(id)
                    .filter(|device| device.peer.authorized(peers));
                let counts = device.map(|device| lock(&device.counts));
                Some(
                    counts
                        .as_deref()
                        .unwrap_or(&Counts::default())
                        .row(peer.name()),
                )
            })
            .collect()
    }
}

impl Counts {
    fn row(&self, name: &str) -> DaemonRelayDevice {
        DaemonRelayDevice {
            name: BoundedText::new(name.to_owned()).expect("trust names fit the status text bound"),
            connected: self.connected,
            path: self.path.as_ref().map(|path| *path.borrow()),
            last_frame_out_age_ms: self.last_out.map(age),
            last_frame_in_age_ms: self.last_in.map(age),
            reconnect_count: count(self.connections.saturating_sub(1)),
            rejected_frame_count: count(self.rejected),
        }
    }
}

impl Connection {
    pub(super) fn activity(&self) -> Activity {
        Activity(Arc::clone(&self.0))
    }
}

impl Activity {
    pub(super) fn sent(&self) {
        lock(&self.0).last_out = Some(Instant::now());
    }

    pub(super) fn received(&self) {
        lock(&self.0).last_in = Some(Instant::now());
    }

    pub(super) fn refused(&self) {
        let mut counts = lock(&self.0);
        counts.rejected = counts.rejected.saturating_add(1);
    }

    pub(super) fn show(&self, path: watch::Receiver<ChannelPath>) -> Showing {
        lock(&self.0).path = Some(path);
        Showing(Arc::clone(&self.0))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        lock(&self.0).connected = false;
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        lock(&self.0).path = None;
    }
}

fn age(last: Instant) -> SafeInt<0> {
    count(u64::try_from(last.elapsed().as_millis()).unwrap_or(u64::MAX))
}

fn count(number: u64) -> SafeInt<0> {
    SafeInt::new(number.min(MAX_SAFE_INTEGER)).expect("the count is capped")
}
