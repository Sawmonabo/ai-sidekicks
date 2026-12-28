//! One receipt bit per position. The inventory is immutable and authenticated from the
//! final page back to the first, so no unapproved name or extent reaches a disk writer.

use std::io;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::session::transfer::blocks::{
    SessionTransferBlock as Block, SessionTransferGaps, SessionTransferGapsResponse,
    SessionTransferInventory, SessionTransferInventoryRequest as Inventory, SessionTransferPage,
    SessionTransferRange, SessionTransferSend, SessionTransferSendRequest, TRANSFER_PAGE_SIZE,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::data_folder::removal::StoredTree;
use tokio_util::sync::CancellationToken;

use super::store::statement;
use super::{SessionTransfers, changed, digest, internal, remote_error, storage};

mod capture;
mod delivery;
mod files;
mod inventory;
mod recovery;

pub(super) use capture::capture;
pub(super) use delivery::send;
pub(super) use inventory::{clear, final_page, reserve, verify};

type Number = SafeInt<0>;

/// Bound disk records, digest work and empty payloads independently of declared bytes.
pub(super) const MAX_LEAVES: usize = 1 << 20;

pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    transfers: &Arc<SessionTransfers>,
) -> Result<(), RegistrationError> {
    macro_rules! register {
        ($method:ident, $run:path, $($id:ident).+) => {{
            let service = Arc::clone(transfers);
            registry.register::<$method, _>(
                move |request: <$method as Method>::Params, context: HandlerContext| {
                    let service = Arc::clone(&service);
                    let lock = Arc::clone(&service.operations);
                    let id = request.$($id).+;
                    async move {
                        // Keep the operation until disk and SQLite finish, even on link loss.
                        lock.run_held(id, async move {
                            let root = service.receive_blocks(id, &context).await?;
                            $run(&service, root, request, context.cancellation).await
                        }, |_| {}).await.map_err(internal)?
                    }.boxed()
                },
            )?;
        }};
    }
    register!(SessionTransferInventory, inventory::admit, transfer_id);
    register!(SessionTransferGaps, recovery::gaps, transfer_id);
    register!(SessionTransferSend, recovery::receive, page.transfer_id);
    Ok(())
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), HandlerError> {
    if cancel.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    Ok(())
}

fn disk(error: io::Error) -> HandlerError {
    if error.kind() == io::ErrorKind::Interrupted {
        HandlerError::Canceled
    } else {
        internal(error)
    }
}
