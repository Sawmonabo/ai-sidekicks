//! The relaunches whose minted binding has no row yet: a driver's write to one waits until the
//! resume records the row or the relaunch ends without it, its future dropped included.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::SetOnce;

// Each unrecorded relaunch's binding, with the mark set once it is recorded or its relaunch ends.
type Marks = Arc<Mutex<HashMap<RuntimeBindingId, Arc<SetOnce<()>>>>>;

/// The minted bindings of the relaunches in flight whose rows are not recorded yet.
#[derive(Default)]
pub(crate) struct UnrecordedRelaunches {
    pub(super) marks: Marks,
}

impl UnrecordedRelaunches {
    /// Marks `binding_id` unrecorded until the answered hold drops or [`Self::settle`] runs.
    pub(crate) fn mark(&self, binding_id: RuntimeBindingId) -> UnrecordedRelaunch {
        lock(&self.marks).insert(binding_id.clone(), Arc::new(SetOnce::new()));
        UnrecordedRelaunch {
            marks: Arc::clone(&self.marks),
            binding_id,
        }
    }

    /// Waits while `binding_id` is marked unrecorded; at once for any other binding.
    pub(crate) async fn wait_for_row(&self, binding_id: &RuntimeBindingId) {
        let mark = lock(&self.marks).get(binding_id).cloned();
        if let Some(settled) = mark {
            settled.wait().await;
        }
    }

    /// Ends the waits on `binding_id`, recorded or forgotten.
    pub(crate) fn settle(&self, binding_id: &RuntimeBindingId) {
        settle(&self.marks, binding_id);
    }
}

/// A relaunch's hold of its minted binding while that binding's row is not recorded: dropped as
/// the relaunch ends, however it ends, it ends every wait on the binding.
#[must_use = "dropping the hold ends the waits on the binding before its row is recorded"]
pub struct UnrecordedRelaunch {
    marks: Marks,
    binding_id: RuntimeBindingId,
}

impl Drop for UnrecordedRelaunch {
    fn drop(&mut self) {
        settle(&self.marks, &self.binding_id);
    }
}

// Removes `binding_id`'s mark from `marks` and ends its waits; one already settled is gone.
fn settle(marks: &Marks, binding_id: &RuntimeBindingId) {
    if let Some(settled) = lock(marks).remove(binding_id) {
        // Each mark is set once, by whichever of its record, forget or drop comes first.
        let _first = settled.set(()).is_ok();
    }
}
