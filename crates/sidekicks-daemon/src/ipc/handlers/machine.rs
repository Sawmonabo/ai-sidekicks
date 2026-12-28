//! The selected machine's folders and editor choices.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_browser::page_link::PageLink;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::editor::MachineEditorList;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};

use crate::ipc::local_gateway::page_host::PageHostRole;

pub(crate) mod folder;

/// Ask the current desktop even when no page is open. Its failure diagnostics can
/// contain installation paths, so only the classified refusal reaches the caller.
pub(crate) fn register_editor_list(
    builder: &mut MethodRegistryBuilder,
    host: Arc<PageHostRole>,
) -> Result<(), RegistrationError> {
    builder.register::<MachineEditorList, _>(move |params, _context| {
        let host = Arc::clone(&host);
        async move {
            host.call::<MachineEditorList>(&params)
                .await
                .map_err(|error| {
                    DomainError::new(
                        "Couldn’t load editors on this computer.",
                        RefusalCode::MachineEditorListUnavailable,
                    )
                    .with_source(RedactedError::new(&error))
                    .into()
                })
        }
        .boxed()
    })
}
