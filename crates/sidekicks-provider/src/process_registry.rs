//! Which provider process runs each session, as the daemon started it: one daemon-wide count of
//! provider spawns, never reused, and the identity of each session's live process. Each driver
//! records its process at spawn and removes it at exit, each told, in order, to the daemon's
//! listener where one is set.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::pending::PendingSessions;
use tokio_util::sync::CancellationToken;

use crate::process_identity::{ProviderProcessIdentity, ProviderProcessIds};

/// Told of each session's provider process as the registry records it and as it exits. Each call
/// is made under the registry's lock, so the calls for one session arrive in their order; a
/// listener answers at once, takes no lock the registry's holder could be waiting on, and runs any
/// longer work on its own task.
pub trait ProviderProcessListener: Send + Sync {
    /// `identity` now runs `session_id`, in place of any process before it.
    fn process_started(&self, session_id: SessionId, identity: ProviderProcessIdentity);

    /// `identity`, the process that ran `session_id`, has exited and no later one runs it.
    fn process_ended(&self, session_id: SessionId, identity: ProviderProcessIdentity);
}

/// The daemon's provider processes by session, and the count their spawn sequences come from.
#[derive(Default)]
pub struct ProviderProcessRegistry {
    // Relaxed is enough: an identity is published to readers through the map's lock.
    spawn_count: AtomicU64,
    processes: Mutex<HashMap<SessionId, ProviderProcessIdentity>>,
    // Interactive clients are independent writers, never a source of agent authority.
    terminals: Mutex<HashMap<SessionId, CancellationToken>>,
    listener: Option<Arc<dyn ProviderProcessListener>>,
}

/// An interactive client's exclusive reservation, from launch through PTY exit.
pub struct TerminalWriter {
    registry: Arc<ProviderProcessRegistry>,
    reference: SessionId,
    session_id: SessionId,
    changes: Arc<PendingSessions>,
}

impl Drop for TerminalWriter {
    fn drop(&mut self) {
        let ended = lock(&self.registry.terminals).remove(&self.reference);
        if let Some(ended) = ended {
            ended.cancel();
            self.changes.add(self.session_id);
        }
    }
}

impl ProviderProcessRegistry {
    /// A registry that tells `listener` of each process it records and each recorded exit.
    pub fn with_listener(listener: Arc<dyn ProviderProcessListener>) -> Self {
        Self {
            listener: Some(listener),
            ..Self::default()
        }
    }

    /// Reserve the exact provider, place, home and native conversation named by
    /// `reference`. A second opening cannot replace a client still at a prompt.
    pub fn reserve_terminal(
        self: &Arc<Self>,
        reference: SessionId,
        session_id: SessionId,
        changes: Arc<PendingSessions>,
    ) -> Option<TerminalWriter> {
        {
            let mut terminals = lock(&self.terminals);
            let Entry::Vacant(entry) = terminals.entry(reference) else {
                return None;
            };
            entry.insert(CancellationToken::new());
        }
        changes.add(session_id);
        Some(TerminalWriter {
            registry: Arc::clone(self),
            reference,
            session_id,
            changes,
        })
    }

    /// Wait for this conversation's current terminal to release it, if held.
    pub fn terminal_exit(&self, reference: SessionId) -> Option<impl Future<Output = ()> + use<>> {
        lock(&self.terminals)
            .get(&reference)
            .cloned()
            .map(CancellationToken::cancelled_owned)
    }

    /// A process whose descendants can be attributed to this session alone. A service shared by
    /// several sessions cannot establish which one started a command.
    pub fn exclusive_process_id(&self, session_id: &SessionId) -> Option<u32> {
        let processes = lock(&self.processes);
        let identity = processes.get(session_id)?;
        processes
            .iter()
            .all(|(id, other)| id == session_id || other != identity)
            .then_some(identity.process_id)
    }

    /// The next spawn's place in the daemon's one count, which no later spawn repeats.
    pub fn mint_spawn_sequence(&self) -> u64 {
        self.spawn_count.fetch_add(1, Ordering::Relaxed)
    }

    /// Records `identity` as the process now running `session_id`, replacing the one before.
    pub fn record(&self, session_id: SessionId, identity: ProviderProcessIdentity) {
        let mut processes = lock(&self.processes);
        processes.insert(session_id, identity);
        if let Some(listener) = &self.listener {
            listener.process_started(session_id, identity);
        }
    }

    /// Removes `session_id`'s entry when its process, `identity`, has exited; a later process's
    /// entry stays, so a replaced process's late exit never removes its successor. The listener is
    /// told only of a removed entry.
    pub fn remove_exited(&self, session_id: SessionId, identity: ProviderProcessIdentity) {
        let mut processes = lock(&self.processes);
        if processes
            .get(&session_id)
            .is_some_and(|recorded| recorded.spawn_sequence == identity.spawn_sequence)
        {
            processes.remove(&session_id);
            if let Some(listener) = &self.listener {
                listener.process_ended(session_id, identity);
            }
        }
    }
}

impl ProviderProcessIds for ProviderProcessRegistry {
    fn process_identity(&self, session_id: &SessionId) -> Option<ProviderProcessIdentity> {
        lock(&self.processes).get(session_id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::ProviderProcessRegistry;
    use crate::driver::test_registry::fixed_session_id;
    use crate::process_identity::{ProviderProcessIdentity, ProviderProcessIds};

    // Killed by removing a session's entry on any exit without comparing its spawn sequence.
    #[test]
    fn a_replaced_process_exit_leaves_its_successor_recorded() {
        let registry = ProviderProcessRegistry::default();
        let session_id = fixed_session_id();
        let first = ProviderProcessIdentity {
            process_id: 40,
            spawn_sequence: registry.mint_spawn_sequence(),
        };
        let second = ProviderProcessIdentity {
            // The system may give the successor the same process id.
            process_id: 40,
            spawn_sequence: registry.mint_spawn_sequence(),
        };
        assert_ne!(first.spawn_sequence, second.spawn_sequence);
        registry.record(session_id, first);
        registry.record(session_id, second);
        registry.remove_exited(session_id, first);
        assert_eq!(registry.process_identity(&session_id), Some(second));
        registry.remove_exited(session_id, second);
        assert_eq!(registry.process_identity(&session_id), None);
    }
}
