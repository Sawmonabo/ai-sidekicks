//! The whole address a Claude Code server's entry declares, read from the same entry a sign-in
//! through Claude Code copies, its `url` filled as Claude Code fills it before it connects.

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerAddress;

use super::{ClaudeMcpSignInSources, read_sign_in_entry};
use crate::driver::claude::mcp::config::{ClaudeServerEntryReader, URL_MEMBER};
use crate::driver::claude::mcp::machine_probe::variables::expand_remote_address;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, NoPersonServerEntry,
};

/// The text that opens a variable in an entry's `url`, which one left unfilled still holds.
const VARIABLE_OPENING: &str = "${";

/// Reads the whole address each of `requests`' server entries declares, in the requests' order,
/// each `url` filled from the environment `environment_of` composes for its request, an
/// organization's server read from the administrator's MCP file's entry where one declares it;
/// each of the person's files is parsed once for the whole batch. A reading fails with
/// [`DriverError::NoPersonServerEntry`] for a connector, an organization's server the file does not
/// declare read for no account, and an entry that is gone or names no `url`, and as the entry's
/// read or its environment's composition fails.
pub(crate) async fn read_claude_server_addresses(
    sources: &ClaudeMcpSignInSources<'_>,
    requests: Vec<McpServerAddressRead>,
    environment_of: impl Fn(&McpServerAddressRead) -> Result<Vec<(String, String)>, DriverError>,
) -> Vec<Result<McpServerAddressReading, DriverError>> {
    let mut entries = ClaudeServerEntryReader::new(&sources.person, &sources.plugin_home);
    let mut readings = Vec::with_capacity(requests.len());
    for request in requests {
        let reading = match read_sign_in_entry(
            sources,
            &mut entries,
            &request.binding,
            request.provider_account_id.as_ref(),
        )
        .await
        {
            Ok(entry) => environment_of(&request)
                .map(|environment| address_reading(&entry, &environment, &request)),
            Err(error) => Err(error),
        };
        readings.push(reading.and_then(|reading| reading));
    }
    readings
}

// The whole address `entry` declares for `request`'s binding, its `url` filled from `environment`.
fn address_reading(
    entry: &Map<String, Value>,
    environment: &[(String, String)],
    request: &McpServerAddressRead,
) -> Result<McpServerAddressReading, DriverError> {
    let Some(url) = entry.get(URL_MEMBER).and_then(Value::as_str) else {
        return Err(DriverError::from(NoPersonServerEntry {
            binding: request.binding.clone(),
        }));
    };
    let filled = expand_remote_address(url, environment);
    // A variable with no value and no default stays as written, which a host can still parse.
    if filled.contains(VARIABLE_OPENING) {
        return Ok(McpServerAddressReading::Unreadable);
    }
    Ok(McpServerAddress::new(&filled).map_or(
        McpServerAddressReading::Unreadable,
        McpServerAddressReading::Declared,
    ))
}
