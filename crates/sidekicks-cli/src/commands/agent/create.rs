//! Creation leaves the choice of project folder, name conflicts and ID to the service.

use std::path::Path;

use sidekicks_contracts::agent::definition::pages::AgentDefinitionCreateCall;
use sidekicks_contracts::agent::definition::requests::{
    AgentDefinitionCreateRequest, AgentDefinitionCreateResponse,
};
use sidekicks_contracts::agent::methods::AgentDefinitionCreate;
use sidekicks_contracts::wire::attachment::parse_received;

use super::{CommandClient, read_request};
use crate::commands::one_line;

/// Create once and print the saved name and ID or the entire reply.
/// Return any input or service failure without writing output.
pub(super) async fn create(client: &CommandClient<'_>, file: &Path) -> anyhow::Result<String> {
    let request = read_request(super::REQUEST_KIND, file, client.cancel, |bytes| {
        parse_received::<AgentDefinitionCreateRequest>(bytes, Vec::new())
    })
    .await?;
    let definition = super::delivery::save::<AgentDefinitionCreate>(client, |subscription_id| {
        AgentDefinitionCreateCall {
            subscription_id,
            request,
        }
    })
    .await?;
    let saved = AgentDefinitionCreateResponse { definition };
    client.render(&saved, |reply| {
        Ok(format!(
            "Created {} · {}",
            one_line(reply.definition.name.as_str()),
            reply.definition.definition_id
        ))
    })
}
