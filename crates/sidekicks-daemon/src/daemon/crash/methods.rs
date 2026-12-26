//! `daemon.crashReport.list`: the crash reports this machine keeps, newest first, read from the
//! crash reports folder alone; the dumps they were built from never leave the machine.

use futures::FutureExt as _;
use sidekicks_contracts::daemon::status::{DaemonCrashReportList, DaemonCrashReportListResponse};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::data_folder::removal::RemovalRoot;

use crate::daemon::crash::reports::read_crash_reports;

/// Registers `daemon.crashReport.list` over the data folder `data_folder`. Fails the start when
/// the method is already registered.
pub(crate) fn register_crash_methods(
    registry: &mut MethodRegistryBuilder,
    data_folder: RemovalRoot,
) -> Result<(), RegistrationError> {
    registry.register::<DaemonCrashReportList, _>(
        move |_: EmptyPayload, _context: HandlerContext| {
            let data_folder = data_folder.clone();
            async move {
                let reports = tokio::task::spawn_blocking(move || read_crash_reports(&data_folder))
                    .await
                    .map_err(|failure| HandlerError::Internal(Box::new(failure)))?
                    .map_err(|failure| HandlerError::Internal(Box::new(failure)))?;
                Ok(DaemonCrashReportListResponse { reports })
            }
            .boxed()
        },
    )
}
