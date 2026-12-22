//! Public registry searches, changes to declarations and tools, and sign-in commands.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::mcp::governance::{
    McpRegistrySearch, McpServerDelete, McpServerEnabledUpdate, McpServerSignIn, McpServerSignOut,
    McpServerUpsert, McpToolOverrideClear, McpToolOverrideUpdate,
};
use sidekicks_contracts::mcp::server::registry::McpRegistrySearchRequest;
use sidekicks_contracts::mcp::server::requests::{
    McpServerDeleteRequest, McpServerEnabledUpdateRequest, McpServerSignInRequest,
    McpServerSignOutRequest, McpServerUpsertRequest, McpToolOverrideClearRequest,
    McpToolOverrideUpdateRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_mcp::mutation::service::McpMutationService;
use sidekicks_mcp::registry_search::McpRegistryClient;
use sidekicks_mcp::sign_in::commands::McpSignInCommands;

/// Registers searches, edits, removals, tool overrides and sign-ins. Duplicate methods fail startup.
pub(super) fn register_request_methods(
    registry: &mut MethodRegistryBuilder,
    client: Arc<McpRegistryClient>,
    mutations: &Arc<McpMutationService>,
    sign_ins: &Arc<McpSignInCommands>,
) -> Result<(), RegistrationError> {
    registry.register::<McpRegistrySearch, _>(
        move |request: McpRegistrySearchRequest, _context: HandlerContext| {
            let client = Arc::clone(&client);
            async move {
                client
                    .search(&request)
                    .await
                    .map_err(|error| HandlerError::Refused(DomainError::from(error)))
            }
            .boxed()
        },
    )?;
    macro_rules! register_mutation {
        ($method:ty,$request:ty,$operation:ident) => {{
            let service = Arc::clone(mutations);
            registry.register::<$method, _>(
                move |request: $request, _context: HandlerContext| {
                    let service = Arc::clone(&service);
                    async move {
                        service
                            .$operation(request)
                            .await
                            .map_err(HandlerError::Refused)
                    }
                    .boxed()
                },
            )?;
        }};
    }
    register_mutation!(McpServerUpsert, McpServerUpsertRequest, upsert);
    register_mutation!(McpServerDelete, McpServerDeleteRequest, delete);
    register_mutation!(
        McpServerEnabledUpdate,
        McpServerEnabledUpdateRequest,
        set_enabled
    );
    register_mutation!(
        McpToolOverrideUpdate,
        McpToolOverrideUpdateRequest,
        update_tool_override
    );
    register_mutation!(
        McpToolOverrideClear,
        McpToolOverrideClearRequest,
        clear_tool_override
    );

    let sign_in_commands = Arc::clone(sign_ins);
    registry.register::<McpServerSignIn, _>(
        move |request: McpServerSignInRequest, _context: HandlerContext| {
            let sign_ins = Arc::clone(&sign_in_commands);
            async move { sign_ins.sign_in(request).await }.boxed()
        },
    )?;
    let sign_out_commands = Arc::clone(sign_ins);
    registry.register::<McpServerSignOut, _>(
        move |request: McpServerSignOutRequest, _context: HandlerContext| {
            let sign_ins = Arc::clone(&sign_out_commands);
            async move { sign_ins.sign_out(request).await }.boxed()
        },
    )
}
