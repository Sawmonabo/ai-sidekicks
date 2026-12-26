//! Send the original selection with the patch. A fresh read here could authorize
//! overwriting a change made since the person chose the definition.

use std::path::Path;

use anyhow::ensure;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::agent::methods::AgentDefinitionUpdate;

use super::{CommandClient, read_request};
use crate::commands::{one_line, service_path};
use crate::exit_codes::CommandFailure;

/// Apply one patch and report the verified reply. Fail if the request or
/// reattachment path cannot be read, the service refuses or the ID changes.
pub(super) async fn edit(client: &CommandClient<'_>, file: &Path) -> anyhow::Result<String> {
    let mut patch = read_request::<AgentDefinitionUpdate>(file, client.cancel).await?;
    if let Some(path) = &patch.reattach_file_path {
        patch.reattach_file_path = Some(
            service_path(Path::new(path.as_str()), client.guest, client.cancel)
                .await
                .map_err(|error| {
                    // A path in a private request can itself contain private text.
                    if error.is::<ClientError>() {
                        error
                    } else {
                        CommandFailure::AgentInputInvalid(
                            "Could not resolve reattachFilePath.".into(),
                        )
                        .into()
                    }
                })?,
        );
    }
    let saved = client.call::<AgentDefinitionUpdate>(&patch).await?;
    ensure!(
        saved.definition.definition_id == patch.definition_id,
        "The service returned a different saved agent"
    );
    client.render(&saved, |reply| {
        Ok(format!(
            "Updated {} · {}",
            one_line(reply.definition.name.as_str()),
            reply.definition.definition_id
        ))
    })
}
