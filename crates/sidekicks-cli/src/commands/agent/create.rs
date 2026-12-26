//! Creation leaves the choice of project folder, name conflicts and ID to the service.

use std::path::Path;

use sidekicks_contracts::agent::methods::AgentDefinitionCreate;

use super::{CommandClient, read_request};
use crate::commands::one_line;

/// Create once and print the saved name and ID or the entire reply.
/// Return any input or service failure without writing output.
pub(super) async fn create(client: &CommandClient<'_>, file: &Path) -> anyhow::Result<String> {
    let request = read_request::<AgentDefinitionCreate>(file, client.cancel).await?;
    let saved = client.call::<AgentDefinitionCreate>(&request).await?;
    client.render(&saved, |reply| {
        Ok(format!(
            "Created {} · {}",
            one_line(reply.definition.name.as_str()),
            reply.definition.definition_id
        ))
    })
}
