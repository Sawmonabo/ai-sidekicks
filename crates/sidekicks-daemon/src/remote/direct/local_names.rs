//! A single multicast resolver shared by all pending ICE lookups. The daemon keeps only one
//! listener per hostname, so callers for the same name must share even the first answer.

use std::collections::HashMap;
use std::error::Error;
use std::net::IpAddr;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use mdns_sd::{DaemonStatus, HostnameResolutionEvent, Receiver, ServiceDaemon};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const LOOKUP_MS: u64 = 1_000;

#[derive(Default)]
pub(super) struct LocalNames(Mutex<Pending>);

#[derive(Default)]
struct Pending {
    daemon: Option<ServiceDaemon>,
    queries: HashMap<String, Query>,
}

type Answer = Shared<BoxFuture<'static, Option<IpAddr>>>;

struct Query {
    answer: Answer,
    callers: usize,
}

impl LocalNames {
    /// Resolve one ICE address. Cancel with the generation and drain the future so the last
    /// caller always observes the daemon's exit before teardown completes.
    pub(super) async fn resolve(&self, name: &str, end: &CancellationToken) -> Option<IpAddr> {
        let mut name = name.to_ascii_lowercase();
        if !name.ends_with('.') {
            name.push('.');
        }
        if !name.ends_with(".local.") || end.is_cancelled() {
            return None;
        }
        let lookup = {
            let mut pending = self.0.lock().await;
            if end.is_cancelled() {
                return None;
            }
            match pending.subscribe(&name).await {
                Ok(answer) => answer,
                Err(error) => {
                    tracing::debug!(error = error.as_ref(), "local candidate lookup unavailable");
                    pending.stop_if_idle().await;
                    return None;
                }
            }
        };
        let address = tokio::select! {
            () = end.cancelled() => None,
            address = lookup => address,
        };
        let mut pending = self.0.lock().await;
        let query = pending
            .queries
            .get_mut(&name)
            .expect("lookup holds a caller");
        query.callers -= 1;
        if query.callers == 0 {
            pending.queries.remove(&name);
            pending.stop_if_idle().await;
        }
        address
    }
}

impl Pending {
    async fn subscribe(&mut self, name: &str) -> Result<Answer, Box<dyn Error + Send + Sync>> {
        if let Some(query) = self.queries.get_mut(name) {
            query.callers += 1;
            return Ok(query.answer.clone());
        }
        if self.daemon.is_none() {
            let daemon = tokio::task::spawn_blocking(ServiceDaemon::new).await??;
            self.daemon.insert(daemon).set_ip_check_interval(0)?;
        }
        let daemon = self.daemon.as_ref().expect("resolver initialized");
        let events = daemon.resolve_hostname(name, Some(LOOKUP_MS))?;
        let answer = first_address(events).boxed().shared();
        self.queries.insert(
            name.to_owned(),
            Query {
                answer: answer.clone(),
                callers: 1,
            },
        );
        Ok(answer)
    }

    async fn stop_if_idle(&mut self) {
        if !self.queries.is_empty() {
            return;
        }
        let Some(daemon) = self.daemon.take() else {
            return;
        };
        loop {
            match daemon.shutdown() {
                Ok(status) => {
                    if !matches!(status.recv_async().await, Ok(DaemonStatus::Shutdown)) {
                        tracing::warn!("multicast resolver closed without confirming shutdown");
                    }
                    return;
                }
                // Exit uses the same bounded command channel as lookups. No caller can enqueue
                // another command while the last caller is draining it.
                Err(mdns_sd::Error::Again) => tokio::task::yield_now().await,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "multicast resolver shutdown failed"
                    );
                    return;
                }
            }
        }
    }
}

async fn first_address(events: Receiver<HostnameResolutionEvent>) -> Option<IpAddr> {
    while let Ok(event) = events.recv_async().await {
        match event {
            HostnameResolutionEvent::AddressesFound(_, addresses) => {
                if addresses.len() != 1 {
                    return None;
                }
                return addresses.iter().next().map(mdns_sd::ScopedIp::to_ip_addr);
            }
            HostnameResolutionEvent::SearchTimeout(_)
            | HostnameResolutionEvent::SearchStopped(_) => {
                return None;
            }
            HostnameResolutionEvent::SearchStarted(_)
            | HostnameResolutionEvent::AddressesRemoved(..) => {}
            _ => {}
        }
    }
    None
}
