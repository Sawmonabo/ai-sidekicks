//! The serving socket's watch: a connection's end releases the shells' holds bound to it, a
//! connection that fails is logged, its handshake and subscriptions dropped by the connection's own
//! close, and a listener that fails marks the daemon degraded in its status read.

use std::error::Error;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::daemon::status::DaemonProcessState;
use sidekicks_ipc::in_flight_mutations::InFlightMutations;
use sidekicks_ipc::registry::TransportId;
use sidekicks_shell::table::ShellTable;
use sidekicks_std::mutex_lock::lock;

use crate::ipc::local_gateway::{SupervisionDisconnectReason, SupervisionHooks};

/// Startup can still fail after a database or listener fault. Keep the fault until readiness
/// so clients can rely on both Running and Degraded to mean startup completed.
pub(crate) struct ProcessStateTracker {
    state: Mutex<ProcessState>,
}

enum ProcessState {
    Starting { degraded: bool },
    Ready { degraded: bool },
    Stopping,
}

/// The serving socket's hooks.
pub(crate) struct ServingSocketHooks {
    /// New connections and mutating calls share the restart decision.
    pub(super) in_flight: Arc<InFlightMutations>,
    /// The daemon's place in its life, degraded on a listener failure.
    pub(super) process_state: Arc<ProcessStateTracker>,
    /// Every session's shells, whose holds bound to a connection its end releases.
    pub(super) shells: Arc<ShellTable>,
}

impl ProcessStateTracker {
    /// A tracker of a daemon that is starting.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ProcessState::Starting { degraded: false }),
        })
    }

    /// Where the daemon is now.
    pub(crate) fn read(&self) -> DaemonProcessState {
        match *lock(&self.state) {
            ProcessState::Starting { .. } => DaemonProcessState::Starting,
            ProcessState::Ready { degraded: false } => DaemonProcessState::Running,
            ProcessState::Ready { degraded: true } => DaemonProcessState::Degraded,
            ProcessState::Stopping => DaemonProcessState::Stopping,
        }
    }

    /// Publish readiness with any faults recorded during startup.
    pub(crate) fn mark_ready(&self) {
        let mut state = lock(&self.state);
        if let ProcessState::Starting { degraded } = *state {
            *state = ProcessState::Ready { degraded };
        }
    }

    /// Record a fault unless the service is already stopping.
    pub(crate) fn mark_degraded(&self) {
        match &mut *lock(&self.state) {
            ProcessState::Starting { degraded } | ProcessState::Ready { degraded } => {
                *degraded = true;
            }
            ProcessState::Stopping => {}
        }
    }

    /// The stop has begun.
    pub(crate) fn mark_stopping(&self) {
        *lock(&self.state) = ProcessState::Stopping;
    }
}

impl SupervisionHooks for ServingSocketHooks {
    fn accepting(&self) -> bool {
        self.in_flight.is_accepting()
    }

    fn on_disconnect(&self, transport: TransportId, _reason: SupervisionDisconnectReason) {
        self.shells.release_connection(transport);
    }

    fn on_error(&self, transport: TransportId, error: &(dyn Error + 'static)) {
        tracing::warn!(
            transport = transport.0,
            error,
            "a connection to the daemon failed"
        );
    }

    fn on_listener_error(&self, error: &(dyn Error + 'static)) {
        tracing::error!(
            error,
            "the daemon's listener failed, so the daemon serves degraded"
        );
        self.process_state.mark_degraded();
    }
}
