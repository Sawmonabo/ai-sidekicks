//! `mcp.server.list` and `mcp.server.read`, answered from the MCP server inventory: a binding the
//! inventory does not hold is refused by its code, a list names each provider whose read failed
//! beside the others' rows, a read answers a driver's failure as the driver's error answers a call,
//! and any other source it could not read is a fault.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::mcp::governance::{McpServerList, McpServerRead, McpServerReconnect};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::{
    McpServerListRequest, McpServerReadResponse, McpServerReconnectRequest,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_mcp::inventory_service::McpInventoryService;

/// Registers `mcp.server.list` and `mcp.server.read` over `inventory`. Fails the start when one is
/// already registered.
pub(super) fn register_inventory_methods(
    registry: &mut MethodRegistryBuilder,
    inventory: &Arc<McpInventoryService>,
    client: Arc<sidekicks_mcp::client::McpClient>,
) -> Result<(), RegistrationError> {
    let reconnect_inventory = Arc::clone(inventory);
    registry.register::<McpServerReconnect, _>(
        move |request: McpServerReconnectRequest, _context: HandlerContext| {
            let inventory = Arc::clone(&reconnect_inventory);
            let client = Arc::clone(&client);
            async move { inventory.reconnect(&client, &request).await }.boxed()
        },
    )?;
    let list_inventory = Arc::clone(inventory);
    registry.register::<McpServerList, _>(
        move |request: McpServerListRequest, _context: HandlerContext| {
            let inventory = Arc::clone(&list_inventory);
            async move { inventory.list(&request).await.map_err(HandlerError::from) }.boxed()
        },
    )?;
    let read_inventory = Arc::clone(inventory);
    registry.register::<McpServerRead, _>(
        move |binding: McpServerBindingRef, _context: HandlerContext| {
            let inventory = Arc::clone(&read_inventory);
            async move {
                let server = inventory.read(&binding).await.map_err(HandlerError::from)?;
                Ok(McpServerReadResponse { server })
            }
            .boxed()
        },
    )
}
