//! Both list observations and explicit opens select from Preview's discovery loop.
//! A Windows share keeps the first unambiguous location until the person removes it.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use futures::future::BoxFuture;
pub(crate) use sidekicks_browser::dev_servers::PortListeningSink;
use sidekicks_browser::dev_servers::{PortListening, SharedListener};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::wire::integer::Port;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::WriteError;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{SharedPort, SharedPortList, SharedPorts, store};

/// Every listed port's listener, by port. Missing and ambiguous ports have no entry.
pub(super) type PortListeningReadings = HashMap<Port, PortListening>;

/// The shared browser serves the list and explicit connections from one discovery pass.
pub(crate) trait SharedPortListeningSource: Send + Sync {
    /// A guest watcher is available only on a configured WSL host.
    fn serving_guests(&self) -> Option<watch::Receiver<Vec<WslPlace>>>;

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
    fn serving_guests(&self) -> Option<watch::Receiver<Vec<WslPlace>>> {
        self.serving_guests()
    }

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
    /// Keep the existing discovery loop interested while an authorized machine
    /// has serving guests, even if nobody is looking at the shared ports list.
    pub(super) fn follow_guests(
        self: &Arc<Self>,
        list: &mut SharedPortList,
        stop: &CancellationToken,
    ) {
        let Some(mut guests) = self.listening_source.serving_guests() else {
            return;
        };
        // Neither a held listener nor a scan from a previous enrollment can
        // authorize activity for this one.
        for reading in list.listening.values_mut() {
            reading.release();
        }
        list.refresh_listed();
        let ports = Arc::downgrade(self);
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut follow = None;
            while !stop.is_cancelled() {
                if guests.borrow_and_update().is_empty() {
                    follow = None;
                } else if follow.is_none() {
                    let Some(ports) = ports.upgrade() else { return };
                    follow = Some(ports.follow_listeners());
                }
                tokio::select! {
                    () = stop.cancelled() => return,
                    result = guests.changed() => if result.is_err() { return },
                }
            }
        });
    }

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
                            let reading = readings.get(&shared.port)?;
                            if shared.place.get().is_some() || !reading.current() {
                                return None;
                            }
                            Some((Arc::clone(shared), reading.place()?.clone()))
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
                let grant = ports.tunnels.listening_scope();
                let mut accepted = HashMap::new();
                let list = &mut *list;
                for shared in &list.ports {
                    let Some(mut reading) = readings.remove(&shared.port) else {
                        continue;
                    };
                    if !reading.current()
                        || reading.place() != shared.place.get()
                        || shared.closed.is_cancelled()
                    {
                        continue;
                    }
                    if let Some(stop) = &grant {
                        reading.keep_serving(list.listening.get_mut(&shared.port), stop);
                    }
                    accepted.insert(shared.port, reading);
                }
                list.listening = accepted;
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
