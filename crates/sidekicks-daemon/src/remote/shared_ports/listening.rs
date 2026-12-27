//! Both list observations and explicit opens select from Preview's discovery loop.
//! A Windows share keeps the first unambiguous location until the person removes it.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use futures::future::BoxFuture;
pub(crate) use sidekicks_browser::dev_servers::PortListeningSink;
use sidekicks_browser::dev_servers::{PortListening, SharedListener};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::WriteError;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{SharedPort, SharedPorts, store};

/// Every listed port's listener, by port. Missing and ambiguous ports have no entry.
pub(super) type PortListeningReadings = HashMap<Port, PortListening>;

/// The shared browser serves the list and explicit connections from one discovery pass.
pub(crate) trait SharedPortListeningSource: Send + Sync {
    /// Follow the list until canceled. Only a nonempty list keeps readings active.
    fn follow(
        &self,
        listed: watch::Receiver<Arc<[Port]>>,
        sink: PortListeningSink,
        stop: CancellationToken,
    );

    /// Resolve a fresh destination for one connection. Only a single-place host may use
    /// the ordinary native dial (`None`). Missing or conflicting Windows targets fail.
    fn resolve(&self, port: Port) -> BoxFuture<'_, io::Result<Option<SharedListener>>>;
}

impl<L: sidekicks_browser::page_link::PageLink + 'static> SharedPortListeningSource
    for sidekicks_browser::host::Browser<L>
{
    fn follow(
        &self,
        listed: watch::Receiver<Arc<[Port]>>,
        sink: PortListeningSink,
        stop: CancellationToken,
    ) {
        self.follow_listeners(listed, stop, sink);
    }

    fn resolve(&self, port: Port) -> BoxFuture<'_, io::Result<Option<SharedListener>>> {
        Box::pin(self.shared_listener(port))
    }
}

impl SharedPorts {
    /// A scan cannot attach to a replacement grant, even if a fast remove and add produced
    /// an identical list. Stop and instance are rechecked before publishing the reading.
    pub(super) fn listening_sink(self: &Arc<Self>, stop: CancellationToken) -> PortListeningSink {
        let ports = Arc::downgrade(self);
        Arc::new(move |listed, mut readings| {
            let ports = ports.upgrade();
            let stop = stop.clone();
            Box::pin(async move {
                let Some(ports) = ports else { return };
                let pending = {
                    let list = lock(&ports.list);
                    if stop.is_cancelled() || !Arc::ptr_eq(&listed, &list.listed.borrow()) {
                        return;
                    }
                    list.ports
                        .iter()
                        .filter_map(|shared| {
                            if shared.place.get().is_some() {
                                return None;
                            }
                            Some((
                                Arc::clone(shared),
                                readings.get(&shared.port)?.place.clone()?,
                            ))
                        })
                        .collect()
                };
                if let Err(error) = ports.remember(pending).await {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Couldn't keep the shared port's location"
                    );
                }
                let mut list = lock(&ports.list);
                if stop.is_cancelled() || !Arc::ptr_eq(&listed, &list.listed.borrow()) {
                    return;
                }
                let before = list.frame();
                for shared in &list.ports {
                    if readings
                        .get(&shared.port)
                        .is_some_and(|reading| reading.place.as_ref() != shared.place.get())
                    {
                        readings.remove(&shared.port);
                    }
                }
                list.listening = readings;
                if list.frame() != before {
                    list.announce_frame();
                }
            })
        })
    }

    /// Keep the place before announcing a listener or sending any bytes to it. Serialize
    /// with removal and let the commit update only the exact share that was observed.
    pub(super) async fn remember(
        &self,
        mut pending: Vec<(Arc<SharedPort>, Place)>,
    ) -> Result<(), WriteError> {
        if pending.is_empty() {
            return Ok(());
        }
        let _change = self.changes.lock().await;
        pending.retain(|(shared, _)| !shared.closed.is_cancelled() && shared.place.get().is_none());
        if pending.is_empty() {
            return Ok(());
        }
        let writes = pending
            .iter()
            .map(|(shared, place)| store::remember_place(shared.port, place))
            .collect();
        self.writer
            .write_then(
                writes,
                Box::new(move |_| {
                    for (shared, place) in pending {
                        shared.place.get_or_init(|| place);
                    }
                }),
            )
            .await?;
        Ok(())
    }
}
