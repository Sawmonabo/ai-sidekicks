//! One browser serves interactive preview, workflows and the approved session tools.

use super::{MethodInputsError, MethodInputsStart};
use crate::ipc::local_gateway::page_host::PageHostRole;
use crate::remote::shared_ports::SharedPorts;
use crate::remote::shared_ports::methods::register_shared_port_methods;
use sidekicks_browser::host::Browser;
use sidekicks_ipc::registry::MethodRegistryBuilder;
use std::sync::Arc;

/// Opens the shared browser and registers the local client before workflows are prepared.
pub(super) async fn register(
    builder: &mut MethodRegistryBuilder,
    page_host: Arc<PageHostRole>,
    start: &MethodInputsStart<'_>,
) -> Result<(Arc<Browser<PageHostRole>>, Arc<SharedPorts>), MethodInputsError> {
    let staging = sidekicks_browser::saves::Staging::start(start.data_folder.path())
        .await
        .map_err(MethodInputsError::Preview)?;
    let browser = Arc::new(Browser::new(
        Arc::clone(&page_host),
        sidekicks_browser::headless::Launch {
            folder: start.data_folder.path().join("browser"),
            staging,
            headroom: start.artifacts.memory_gate.headroom_bytes(),
            spawner: start.spawner.clone(),
            environment: start.base_environment.clone(),
            settings: start.live_settings.clone(),
            stop: start.work_stop.clone(),
        },
        Arc::clone(&start.database.pool),
        Arc::clone(&start.database.writer),
    ));
    crate::ipc::handlers::preview::register(
        builder,
        Arc::clone(&browser),
        page_host,
        start.artifacts.attachments.clone(),
        Arc::clone(&start.artifacts.pipeline),
    )?;
    let ports = SharedPorts::open(
        &start.database.pool,
        Arc::clone(&start.database.writer),
        browser.clone(),
    )
    .await?;
    register_shared_port_methods(builder, Arc::clone(&ports))?;
    Ok((browser, ports))
}
