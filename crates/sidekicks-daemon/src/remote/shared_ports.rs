//! The ports this machine shares with the person's other devices: the list, kept in the database
//! and in memory, each port's close signal, the readers of the list, and the loopback connect that
//! checks the list before it dials.
//!
//! A change to the list runs one at a time under the change lock, in one order: the table is
//! written, memory follows, a removed port's signal fires, then every reader gets the new list. A
//! failed write so changes nothing, and no reader sees a list the table does not hold. Memory and
//! the readers sit under a second lock no holder keeps across an await, so a connect answers from
//! memory at once, even while a change waits on its write.

use std::sync::{Arc, Mutex, Weak};

use jiff::{SignedDuration, Timestamp};
use sidekicks_contracts::preview::port::{PreviewPortShareListFrame, PreviewSharedPort};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::stream::latest_value::{LatestValueOutlet, LatestValueOutlets};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::remote::shared_ports::listening::{
    PortListeningReadings, PortListeningSink, SharedPortListeningSource,
};
use crate::remote::shared_ports::loopback::{
    SharedPortConnectError, SharedPortConnection, connect_loopback, is_reached_by_loopback_connect,
};
use crate::remote::shared_ports::store::{
    SharedPortsReadError, delete_every_shared_port, delete_shared_port, insert_shared_port,
    read_shared_ports,
};

pub(crate) mod listening;
pub(crate) mod loopback;
pub(crate) mod methods;
pub(crate) mod schema;
pub(crate) mod store;

/// Why a port could not be shared.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SharedPortAddError {
    /// The port is shared already; nothing changed.
    #[error("port {} is already shared", port.get())]
    AlreadyShared {
        /// The port.
        port: Port,
    },
    /// The row was not stored, so nothing changed.
    #[error(transparent)]
    Write(#[from] WriteError),
}

/// The shared-ports list with its close signals and readers; see the module doc.
pub(crate) struct SharedPorts {
    writer: Arc<DatabaseWriter>,
    listening_source: Arc<dyn SharedPortListeningSource>,
    /// Runs add, remove and clear one at a time, held across each one's write.
    changes: tokio::sync::Mutex<()>,
    /// The list in memory and its readers; never held across an await.
    list: Mutex<SharedPortList>,
}

/// One shared port in memory.
struct SharedPort {
    port: Port,
    added_at: WireInstant,
    /// Fired when the port stops being shared; every open connection on it holds a child.
    closed: CancellationToken,
}

struct SharedPortList {
    /// The shared ports, in the order they were added.
    ports: Vec<SharedPort>,
    /// What the listening source last read, cleared when a new follow starts.
    listening: PortListeningReadings,
    /// The listed ports the listening source follows.
    listed: watch::Sender<Vec<Port>>,
    /// Each reader's outlet.
    readers: LatestValueOutlets<PreviewPortShareListFrame>,
    /// Stops the listening source's follow, held while any reader reads the list.
    listening_follow: Option<CancellationToken>,
}

impl SharedPorts {
    /// The list as the table keeps it, each port with a fresh close signal; `listening_source`
    /// says what listens on each port while anyone reads the list. Fails with
    /// [`SharedPortsReadError`] when the table cannot be read.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the daemon's start opens the shared ports once its database is open"
        )
    )]
    pub(crate) async fn open(
        reads: &DatabaseReadPool,
        writer: Arc<DatabaseWriter>,
        listening_source: Arc<dyn SharedPortListeningSource>,
    ) -> Result<Arc<Self>, SharedPortsReadError> {
        let ports: Vec<SharedPort> = read_shared_ports(reads)
            .await?
            .into_iter()
            .map(|stored| SharedPort {
                port: stored.port,
                added_at: stored.added_at,
                closed: CancellationToken::new(),
            })
            .collect();
        let listed = watch::Sender::new(ports.iter().map(|shared| shared.port).collect());
        Ok(Arc::new(Self {
            writer,
            listening_source,
            changes: tokio::sync::Mutex::new(()),
            list: Mutex::new(SharedPortList {
                ports,
                listening: PortListeningReadings::new(),
                listed,
                readers: LatestValueOutlets::default(),
                listening_follow: None,
            }),
        }))
    }

    /// Shares `port` and answers when it was shared: strictly later than every port already on
    /// the list, so the list's order is the order added even when the clock steps back. Fails with
    /// [`SharedPortAddError::AlreadyShared`] for a listed port, and with
    /// [`SharedPortAddError::Write`] when the row was not stored; either way nothing changes. The
    /// call runs to its answer: a caller never drops its future, which would leave memory behind
    /// the table.
    pub(crate) async fn add(&self, port: Port) -> Result<WireInstant, SharedPortAddError> {
        let _change = self.changes.lock().await;
        let newest = {
            let list = lock(&self.list);
            if list.position(port).is_some() {
                return Err(SharedPortAddError::AlreadyShared { port });
            }
            list.ports
                .last()
                .and_then(|shared| shared.added_at.timestamp())
        };
        let added_at = added_after(newest);
        insert_shared_port(&self.writer, port, &added_at).await?;
        let mut list = lock(&self.list);
        list.ports.push(SharedPort {
            port,
            added_at: added_at.clone(),
            closed: CancellationToken::new(),
        });
        list.announce_list();
        Ok(added_at)
    }

    /// Stops sharing `port` and closes every connection open on it; a port that is not shared
    /// changes nothing. Fails with [`WriteError`] when the row was not removed, with the port
    /// still shared and its connections open. The call runs to its answer: a caller never drops
    /// its future, which would leave memory behind the table.
    pub(crate) async fn remove(&self, port: Port) -> Result<(), WriteError> {
        let _change = self.changes.lock().await;
        if lock(&self.list).position(port).is_none() {
            return Ok(());
        }
        delete_shared_port(&self.writer, port).await?;
        {
            let mut list = lock(&self.list);
            let index = list
                .position(port)
                .expect("only a change removes a port, and the change lock is held");
            list.ports.remove(index).closed.cancel();
            list.announce_list();
        }
        tracing::info!(
            port = port.get(),
            "the port stopped being shared and every connection on it was closed"
        );
        Ok(())
    }

    /// Stops sharing every port and closes every connection open on them, as removing this
    /// machine does. Fails with [`WriteError`] when the rows were not removed, with nothing
    /// changed. The call runs to its answer: a caller never drops its future, which would leave
    /// memory behind the table.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "applying this machine's removal stops every shared port"
        )
    )]
    pub(crate) async fn clear(&self) -> Result<(), WriteError> {
        let _change = self.changes.lock().await;
        if lock(&self.list).ports.is_empty() {
            return Ok(());
        }
        delete_every_shared_port(&self.writer).await?;
        {
            let mut list = lock(&self.list);
            for shared in list.ports.drain(..) {
                shared.closed.cancel();
            }
            list.announce_list();
        }
        tracing::info!("every shared port stopped being shared and its connections were closed");
        Ok(())
    }

    /// Opens a connection to `port`'s server on this machine's loopback, when the port is shared;
    /// its close signal fires when the port stops being shared, a stop that lands during the dial
    /// included. Fails with [`SharedPortConnectError::NotShared`] for an unlisted port, which is
    /// never dialed, and as the loopback connect does.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the port tunnel and the web address's forward open their loopback \
                      connection here"
        )
    )]
    pub(crate) async fn connect(
        &self,
        port: Port,
    ) -> Result<SharedPortConnection, SharedPortConnectError> {
        let closed = {
            let list = lock(&self.list);
            list.position(port)
                .map(|index| list.ports[index].closed.child_token())
        };
        let Some(closed) = closed else {
            tracing::info!(
                port = port.get(),
                "a connection to a port that is not shared was refused"
            );
            return Err(SharedPortConnectError::NotShared { port });
        };
        connect_loopback(port, closed).await
    }

    /// Sends the list as it stands through `outlet`, then every later list, until the answered
    /// detach runs. The first reader starts following what listens on the ports, and the last
    /// one's detach stops it.
    pub(crate) fn follow(
        self: &Arc<Self>,
        outlet: LatestValueOutlet<PreviewPortShareListFrame>,
    ) -> impl FnOnce() + Send + use<> {
        let (id, listening_follow) = {
            let mut list = lock(&self.list);
            let listening_follow = if list.listening_follow.is_none() {
                // Readings from a follow that stopped are stale.
                list.listening.clear();
                let stop = CancellationToken::new();
                list.listening_follow = Some(stop.clone());
                Some((list.listed.subscribe(), stop))
            } else {
                None
            };
            outlet.send(list.frame());
            (list.readers.attach(outlet), listening_follow)
        };
        // Outside the lock, so a source that reads at once can hand its readings straight in.
        if let Some((listed, stop)) = listening_follow {
            let sink = self.listening_sink(stop.clone());
            self.listening_source.follow(listed, sink, stop);
        }
        let shared_ports: Weak<Self> = Arc::downgrade(self);
        move || {
            if let Some(shared_ports) = shared_ports.upgrade() {
                let mut list = lock(&shared_ports.list);
                list.readers.detach(id);
                if list.readers.is_empty()
                    && let Some(stop) = list.listening_follow.take()
                {
                    stop.cancel();
                }
            }
        }
    }

    // Takes the readings of the follow `stop` ends, none once it ended.
    fn listening_sink(self: &Arc<Self>, stop: CancellationToken) -> PortListeningSink {
        let shared_ports: Weak<Self> = Arc::downgrade(self);
        Arc::new(move |readings: PortListeningReadings| {
            if let Some(shared_ports) = shared_ports.upgrade() {
                let mut list = lock(&shared_ports.list);
                if stop.is_cancelled() {
                    return;
                }
                let before = list.frame();
                list.listening = readings;
                // A changed reading the frame does not show, such as one at an address the
                // connect does not reach, sends nothing.
                if list.frame() != before {
                    list.announce_frame();
                }
            }
        })
    }
}

impl SharedPortList {
    fn position(&self, port: Port) -> Option<usize> {
        self.ports.iter().position(|shared| shared.port == port)
    }

    fn frame(&self) -> PreviewPortShareListFrame {
        let ports = self
            .ports
            .iter()
            .map(|shared| {
                let listener = self
                    .listening
                    .get(&shared.port)
                    .filter(|listener| is_reached_by_loopback_connect(listener.bound_address));
                PreviewSharedPort {
                    port: shared.port,
                    framework: listener.and_then(|listener| listener.framework.clone()),
                    listening: listener.is_some(),
                    added_at: shared.added_at.clone(),
                }
            })
            .collect();
        PreviewPortShareListFrame { ports }
    }

    // Tells the listening source and every reader of a change to the list.
    fn announce_list(&self) {
        self.listed
            .send_replace(self.ports.iter().map(|shared| shared.port).collect());
        self.announce_frame();
    }

    fn announce_frame(&self) {
        self.readers.send(&self.frame());
    }
}

// The later of now and a millisecond past `newest`, the newest instant on the list.
fn added_after(newest: Option<Timestamp>) -> WireInstant {
    let now = Timestamp::now();
    let after_newest =
        newest.and_then(|newest| newest.checked_add(SignedDuration::from_millis(1)).ok());
    WireInstant::from_timestamp(after_newest.map_or(now, |after_newest| after_newest.max(now)))
        .expect("the clock reads after year 0000")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::wire::integer::Port;
    use sidekicks_ipc::domain_error::refusal_fields;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;

    use super::listening::{PortListeningSink, SharedPortListeningSource};
    use super::loopback::SharedPortConnectError;
    use super::methods::port_not_shared;
    use super::store::SHARED_PORTS_STATEMENT_CAPACITY;
    use super::{SharedPortAddError, SharedPorts};
    use crate::daemon::schema::schema_parts;

    const WAIT: Duration = Duration::from_secs(10);

    async fn open_writer(database: &TestDatabase) -> Arc<DatabaseWriter> {
        Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        )
    }

    struct NoListeners;

    impl SharedPortListeningSource for NoListeners {
        fn follow(
            &self,
            _listed: watch::Receiver<Vec<Port>>,
            _sink: PortListeningSink,
            _stop: CancellationToken,
        ) {
        }
    }

    async fn open_shared_ports(
        database: &TestDatabase,
        writer: Arc<DatabaseWriter>,
    ) -> Arc<SharedPorts> {
        let reads = DatabaseReadPool::new(database.path(), SHARED_PORTS_STATEMENT_CAPACITY);
        SharedPorts::open(&reads, writer, Arc::new(NoListeners))
            .await
            .expect("the shared ports read")
    }

    fn port(number: u16) -> Port {
        Port::new(number).expect("the test names a port number")
    }

    // A listener on an ephemeral port of `address`, which nothing dials unless the test does.
    fn listener_on(address: SocketAddr) -> (TcpListener, Port) {
        let listener = TcpListener::bind(address).expect("the test binds a loopback listener");
        listener
            .set_nonblocking(true)
            .expect("the listener stops blocking");
        let bound = listener.local_addr().expect("the listener has an address");
        (listener, port(bound.port()))
    }

    #[tokio::test]
    async fn a_port_whose_grant_could_not_be_saved_is_never_dialed() {
        let database = TestDatabase::new(schema_parts());
        let writer = open_writer(&database).await;
        let shared_ports = open_shared_ports(&database, Arc::clone(&writer)).await;
        let (listener, listened_port) = listener_on((Ipv4Addr::LOCALHOST, 0).into());
        writer.end(Arc::new(io::Error::other("the test ended the writer")));
        let added = shared_ports.add(listened_port).await;
        assert!(matches!(added, Err(SharedPortAddError::Write(_))));

        let Err(SharedPortConnectError::NotShared { port: refused_port }) =
            shared_ports.connect(listened_port).await
        else {
            panic!("an unlisted port is refused");
        };
        let refusal = port_not_shared(refused_port);
        assert_eq!(refusal.code, RefusalCode::PreviewPortNotShared);
        assert_eq!(
            refusal.detail,
            Some(Box::new(refusal_fields(
                json!({ "port": listened_port.get() })
            )))
        );
        let accepted = listener.accept();
        assert!(
            matches!(&accepted, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "nothing reached the listener: {accepted:?}"
        );
    }

    #[tokio::test]
    async fn a_shared_port_is_reached_when_only_ipv6_is_listening() {
        let database = TestDatabase::new(schema_parts());
        let shared_ports = open_shared_ports(&database, open_writer(&database).await).await;
        let (listener, listened_port) = listener_on((Ipv6Addr::LOCALHOST, 0).into());
        shared_ports
            .add(listened_port)
            .await
            .expect("the port is shared");

        let connection = shared_ports
            .connect(listened_port)
            .await
            .expect("the shared port's server is reached");
        let (stream, _closed) = connection.into_parts();
        assert_eq!(
            stream.peer_addr().expect("the stream has a peer"),
            listener.local_addr().expect("the listener has an address")
        );
        assert!(stream.nodelay().expect("the stream's no-delay reads"));
    }

    // Killed by a remove or a clear that skips the cancel, and by a re-add that keeps the removed
    // port's signal (its new connection would be born closed).
    #[tokio::test]
    async fn stop_sharing_closes_every_connection_open_on_the_port() {
        let database = TestDatabase::new(schema_parts());
        let writer = open_writer(&database).await;
        let shared_ports = open_shared_ports(&database, Arc::clone(&writer)).await;
        let (_first_listener, first_port) = listener_on((Ipv4Addr::LOCALHOST, 0).into());
        let (_second_listener, second_port) = listener_on((Ipv4Addr::LOCALHOST, 0).into());
        shared_ports
            .add(first_port)
            .await
            .expect("the port is shared");
        drop(shared_ports);
        let shared_ports = open_shared_ports(&database, Arc::clone(&writer)).await;
        let connect = async |port: Port| {
            let connection = shared_ports
                .connect(port)
                .await
                .expect("the shared port's server is reached");
            connection.into_parts()
        };
        let (_first_stream, first_closed) = connect(first_port).await;
        let (_second_stream, second_closed) = connect(first_port).await;

        shared_ports
            .remove(first_port)
            .await
            .expect("the port stops being shared");
        for closed in [&first_closed, &second_closed] {
            tokio::time::timeout(WAIT, closed.cancelled())
                .await
                .expect("each connection on the removed port is closed");
        }

        shared_ports
            .add(first_port)
            .await
            .expect("the port is shared again");
        shared_ports
            .add(second_port)
            .await
            .expect("a second port is shared");
        let (_readded_stream, readded_closed) = connect(first_port).await;
        let (_other_stream, other_closed) = connect(second_port).await;
        assert!(
            !readded_closed.is_cancelled(),
            "a re-added port has a fresh signal"
        );

        shared_ports
            .clear()
            .await
            .expect("every port stops being shared");
        assert!(readded_closed.is_cancelled());
        assert!(other_closed.is_cancelled());
        drop(shared_ports);
        let reopened = open_shared_ports(&database, writer).await;
        for port in [first_port, second_port] {
            assert!(matches!(
                reopened.connect(port).await,
                Err(SharedPortConnectError::NotShared { .. })
            ));
        }
    }
}
