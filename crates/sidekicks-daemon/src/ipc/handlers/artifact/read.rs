//! Read a version in a path group and export only its selected original.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_artifact::export::export_artifact;
use sidekicks_artifact::payload_store::PayloadStore;
use sidekicks_artifact::read::read_artifact;
use sidekicks_contracts::artifacts::methods::{ArtifactExport, ArtifactRead};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

/// Registers the read and export calls. Fails if either is already registered.
pub(crate) fn register_artifact_access(
    registry: &mut MethodRegistryBuilder,
    reads: Arc<DatabaseReadPool>,
    payloads: Arc<PayloadStore>,
    data_folder: PathBuf,
    machine_device_id: DeviceId,
) -> Result<(), RegistrationError> {
    let store = Arc::clone(&payloads);
    let pool = Arc::clone(&reads);
    registry.register::<ArtifactExport, _>(move |request, context: HandlerContext| {
        let machine = machine_device_id.clone();
        let data_folder = data_folder.clone();
        let payloads = Arc::clone(&store);
        let reads = Arc::clone(&pool);
        async move {
            if !context.called_on_this_machine(ArtifactExport::DESCRIPTOR.method, &machine)? {
                return Err(HandlerError::from(DomainError::new(
                    "Choose a destination on the machine that holds the file.",
                    RefusalCode::RequestMethodNotAllowed,
                )));
            }
            export_artifact(&reads, payloads, data_folder, request, context.cancellation).await
        }
        .boxed()
    })?;
    registry.register::<ArtifactRead, _>(move |request, _context: HandlerContext| {
        let reads = Arc::clone(&reads);
        let payloads = Arc::clone(&payloads);
        async move { Ok(read_artifact(&reads, &payloads, request).await?) }.boxed()
    })
}
