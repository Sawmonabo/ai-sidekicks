//! One event-driven view of the network for the lifetime of its owner. A change is a reason to
//! try a connection, never proof of connectivity. Linux and Windows re-read gateways on interface
//! events, so a gateway-only change can go unseen there. Link-local addresses are excluded even
//! when they are IPv6 routers. A usable host address does not require a reported gateway.

use std::collections::BTreeSet;
use std::error::Error;
use std::io;
use std::net::IpAddr;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep};
use tokio_util::task::AbortOnDropHandle;

use crate::NetworkEvents;
use crate::network_route::{usable, usable_addresses};

/// An interface address with its network prefix length in bits.
pub use netwatcher::IpRecord as NetworkAddress;

const QUIET: Duration = Duration::from_secs(1);

/// The system's path assessment on macOS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkPathStatus {
    /// No valid path assessment.
    Invalid,
    /// The system has a route.
    Satisfied,
    /// The system has no usable route.
    Unsatisfied,
    /// An attempt can trigger network attachment.
    Satisfiable,
}

/// Usable IP addresses and the path observed with them, independent of enumeration order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkReading {
    /// Host candidates and the prefixes for comparing local subnets.
    pub addresses: BTreeSet<NetworkAddress>,
    /// Usable next hops on default routes. Link-local IPv6 routers are excluded.
    pub gateways: BTreeSet<IpAddr>,
    /// A system path assessment only where the platform supplies one.
    pub path_status: Option<NetworkPathStatus>,
}

/// A live network reading. Dropping the watch ends the native registration and the publisher.
pub struct NetworkWatch {
    current: watch::Receiver<NetworkReading>,
    _publisher: AbortOnDropHandle<()>,
}

impl NetworkWatch {
    /// Subscribe on the running Tokio runtime and wait for the first snapshot. Fails if the
    /// system cannot register for changes or supply the initial reading.
    pub async fn start() -> io::Result<Self> {
        let mut events = NetworkEvents::new()?;
        let first = NetworkEvents::read(events.next().await?).await?;
        let (sender, current) = watch::channel(first);
        let publisher = tokio::spawn(async move {
            if let Err(error) = follow(events, sender).await {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "network change notifications ended"
                );
            }
        });
        Ok(Self {
            current,
            _publisher: AbortOnDropHandle::new(publisher),
        })
    }

    /// Borrow the current reading immediately and await subsequent changes with `changed`.
    pub fn receiver(&self) -> watch::Receiver<NetworkReading> {
        let mut current = self.current.clone();
        current.mark_unchanged();
        current
    }
}

impl NetworkReading {
    /// Normalize interface and gateway addresses identically across native event sources.
    pub(crate) fn new(
        interfaces: impl IntoIterator<Item = netwatcher::Interface>,
        gateways: impl IntoIterator<Item = IpAddr>,
        path_status: Option<NetworkPathStatus>,
    ) -> Self {
        Self {
            addresses: usable_addresses(interfaces).collect(),
            gateways: gateways
                .into_iter()
                .map(|ip| ip.to_canonical())
                .filter(|ip| usable(*ip))
                .collect(),
            path_status,
        }
    }
}

async fn follow(
    mut events: NetworkEvents,
    sender: watch::Sender<NetworkReading>,
) -> io::Result<()> {
    loop {
        let mut event = events.next().await?;
        let quiet = sleep(QUIET);
        tokio::pin!(quiet);
        let latest = loop {
            // Only the wait for a fresh event can lose the race to the timer. Finish any
            // snapshot already begun, including its route read, before considering publication.
            let reading = NetworkEvents::read(event).await;
            tokio::select! {
                biased;
                next = events.next() => {
                    event = next?;
                    quiet.as_mut().reset(Instant::now() + QUIET);
                }
                () = &mut quiet => break reading,
            }
        };
        match latest {
            Ok(reading) => {
                sender.send_if_modified(|current| {
                    if *current == reading {
                        return false;
                    }
                    *current = reading;
                    true
                });
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "could not refresh the network reading"
            ),
        }
    }
}
