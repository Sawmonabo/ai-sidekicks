//! Memory reservations and spend limits checked when the queue admits a run.

use super::MethodInputsError;
use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::session_services::SessionServices;
use crate::orchestration::budget_accountant::{BudgetAccountant, limits::LimitChanges};
use sidekicks_ipc::registry::MethodRegistryBuilder;
use sidekicks_platforms::{available_memory, physical_memory, read_process_peak_bytes};
use sidekicks_queue::memory_gate::{INGEST_WORKER_BYTES, MemoryGate, MemoryGateFigures};
use sidekicks_workflow::packages::QUICK_THREAD_BYTES;
use std::sync::Arc;

/// The queue and the browser reserve the same headroom on this machine.
pub(crate) fn memory_gate() -> Arc<MemoryGate> {
    Arc::new(MemoryGate::new(
        MemoryGateFigures {
            physical_memory_bytes: physical_memory(),
            quick_thread_bytes: QUICK_THREAD_BYTES,
            ingest_worker_bytes: INGEST_WORKER_BYTES,
        },
        Arc::new(available_memory),
        Arc::new(read_process_peak_bytes),
    ))
}

/// Connects the inspector and queue to the same accountant before startup recovery.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    database: &DatabaseFile,
    configuration: &ConfigurationStore,
    session: &SessionServices,
) -> Result<(Arc<BudgetAccountant>, Arc<LimitChanges>), MethodInputsError> {
    let budget = Arc::new(BudgetAccountant::new(
        Arc::clone(&database.pool),
        configuration.follow(),
        Arc::clone(&database.read_damaged_from_sequence),
    ));
    crate::ipc::handlers::session::budget::register(builder, Arc::clone(&budget))?;
    session
        .queue
        .admission()
        .register_spend_hold(Arc::clone(&budget) as _)?;
    let limits = LimitChanges::listen(
        Arc::clone(&budget),
        Arc::clone(&database.writer),
        Arc::clone(&session.engine),
        Arc::clone(&session.queue),
        Arc::clone(&session.appender),
        &database.followers,
    );
    crate::ipc::handlers::session::limits::register(builder, Arc::clone(&limits))?;
    Ok((budget, limits))
}
