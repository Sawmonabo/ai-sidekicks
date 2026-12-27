//! A failed turn start can unwind only its own binding adoption.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;

use crate::session::state::CodexSessionRecord;

/// Each session's latest binding adoption, so a failed start undoes only an adoption no later
/// start made since, even one adopting the same binding.
#[derive(Default)]
pub(crate) struct CodexBindingAdoptions {
    latest_by_session: Mutex<HashMap<SessionId, u64>>,
}

/// One start's adoption of its run's binding as the session's: the binding the session had, and
/// the adoption's place among the session's.
pub(crate) struct CodexBindingAdoption {
    binding_id: RuntimeBindingId,
    /// The old binding to restore if dispatch fails.
    pub(super) previous_binding_id: Option<RuntimeBindingId>,
    generation: u64,
}

impl CodexBindingAdoption {
    /// Whether the session had no binding before this adoption, so its first run records the
    /// conversations it left.
    pub(crate) fn is_first_binding(&self) -> bool {
        self.previous_binding_id.is_none()
    }
}

impl CodexBindingAdoptions {
    /// Makes `binding_id` the binding of `record`'s session.
    pub(crate) fn adopt(
        &self,
        record: &mut CodexSessionRecord,
        binding_id: RuntimeBindingId,
    ) -> CodexBindingAdoption {
        let generation = {
            let mut latest = self.lock();
            let generation = latest
                .get(&record.session_id)
                .map_or(1, |latest| latest + 1);
            latest.insert(record.session_id, generation);
            generation
        };
        let previous_binding_id = record.binding_id.replace(binding_id.clone());
        CodexBindingAdoption {
            binding_id,
            previous_binding_id,
            generation,
        }
    }

    /// Restores the binding `adoption` replaced, while it is still the session's latest adoption
    /// and the session still holds its binding.
    pub(crate) fn undo(&self, record: &mut CodexSessionRecord, adoption: CodexBindingAdoption) {
        let is_latest = self.lock().get(&record.session_id) == Some(&adoption.generation);
        if is_latest && record.binding_id.as_ref() == Some(&adoption.binding_id) {
            record.binding_id = adoption.previous_binding_id;
        }
    }

    /// Forgets a closed session's adoptions.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.lock().remove(&session_id);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, u64>> {
        lock(&self.latest_by_session)
    }
}
