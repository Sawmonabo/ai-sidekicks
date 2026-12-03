//! The machine's installed memory, which every system reports the same way.

use sysinfo::{MemoryRefreshKind, RefreshKind, System};

/// The machine's installed memory in bytes, read from the system on each call, so a caller reads
/// it once at its start. Answers 0 when the system reports none.
pub fn physical_memory() -> u64 {
    System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
    )
    .total_memory()
}
