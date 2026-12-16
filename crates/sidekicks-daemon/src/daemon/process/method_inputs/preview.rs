//! One browser serves interactive preview, workflows and the approved session tools.

use super::{MethodInputsError, MethodInputsStart};
use crate::ipc::local_gateway::page_host::PageHostRole;
use sidekicks_browser::host::Browser;
use sidekicks_ipc::registry::MethodRegistryBuilder;
use std::sync::Arc;

/// Opens the shared browser and registers the local client before workflows are prepared.
pub(super) async fn register(
    builder: &mut MethodRegistryBuilder,
    page_host: Arc<PageHostRole>,
    start: &MethodInputsStart<'_>,
    physical_memory_bytes: u64,
) -> Result<Arc<Browser<PageHostRole>>, MethodInputsError> {
    let browser = Arc::new(Browser::new(
        Arc::clone(&page_host),
        sidekicks_browser::headless::Launch {
            folder: start.data_folder.join("browser"),
            headroom: sidekicks_queue::memory_gate::headroom_bytes(physical_memory_bytes),
            spawner: start.spawner.clone(),
            environment: start.base_environment.clone(),
            settings: start
                .settings
                .watch()
                .await
                .map_err(|error| MethodInputsError::WorkflowEngine(Box::new(error)))?,
            stop: start.work_stop.clone(),
        },
        Arc::clone(&start.database.pool),
        Arc::clone(&start.database.writer),
    ));
    crate::ipc::handlers::preview::register(
        builder,
        Arc::clone(&browser),
        page_host,
        start.data_folder.join("preview-staging"),
    )?;
    Ok(browser)
}
