//! The private project declarations a driver reads when its provider has no such layer.

use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::McpServerBindingRef;

use crate::driver::contract::error::DriverError;
use crate::driver::mcp_server::write::{
    McpServerEntry, McpServerObserved, McpServerWrite, McpServerWriteOutcome,
};

/// The daemon's store of project-only servers. Only the driver handling a binding reads its entry.
pub trait PrivateMcpServers: Send + Sync {
    /// Reads a private declaration for use in memory. Fails if its store cannot be opened.
    fn read<'a>(
        &'a self,
        binding: &'a McpServerBindingRef,
    ) -> BoxFuture<'a, Result<Option<McpServerEntry>, DriverError>>;

    /// Reads the declaration and its version together. Fails as a read does.
    fn observe<'a>(
        &'a self,
        binding: &'a McpServerBindingRef,
    ) -> BoxFuture<'a, Result<McpServerObserved, DriverError>>;

    /// Writes only against the observed version and refuses a concurrent edit.
    fn write<'a>(
        &'a self,
        write: &'a McpServerWrite,
        before: &'a McpServerObserved,
    ) -> BoxFuture<'a, McpServerWriteOutcome>;
}
