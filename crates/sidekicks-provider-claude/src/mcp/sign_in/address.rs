//! Resolve literal entries without launching anything. When a remote entry needs
//! substitution, Claude Code supplies both the complete URL and its effective headers.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntry, McpSignInEntryReading,
    McpSignInSelection, NoPersonServerEntry,
};
use sidekicks_provider::driver::mcp_server::address::{McpSignInEndpoint, names_server_at};
use sidekicks_provider::driver::mcp_server::read::{McpServerSignInSettings, binding_distribution};

use super::owner_client_secret::read_claude_owner_client_secret;
use super::{ClaudeMcpSignInSources, SignInEntry, folder, read_sign_in_entry};
use crate::lifecycle::ClaudeDriver;
use crate::mcp::config::{
    ClaudeOAuthMember, ClaudeServerEntryReader, HEADERS_MEMBER, HTTP_TYPE, OAUTH_MEMBER, SSE_TYPE,
    URL_MEMBER, normalize_transport_type,
};
use crate::mcp::variables::{ClaudePluginPlaceholders, fill_entry_plugin_placeholders};
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;

type Entry = Map<String, Value>;

/// A single declaration for both the server identity and the owner's secret.
pub(crate) async fn read_selected(
    sources: &ClaudeMcpSignInSources<'_>,
    request: &McpServerAddressRead,
    selection: McpSignInSelection,
) -> Result<McpSignInEntryReading, DriverError> {
    let mut entries = ClaudeServerEntryReader::new(&sources.person, &sources.plugin_home);
    let declared = read_sign_in_entry(
        sources,
        &mut entries,
        &request.binding,
        request.provider_account_id.as_ref(),
    )
    .await?;
    let (entry, settings) = match declared.into_sign_in(&request.binding) {
        Ok(pair) => pair,
        Err(DriverError::NoPersonServerEntry(_)) => return Ok(McpSignInEntryReading::Changed),
        Err(error) => return Err(error),
    };
    if !remote(&entry) || Some(&settings) != selection.settings.as_ref() {
        return Ok(McpSignInEntryReading::Changed);
    }
    let profile = profile(sources, &settings)?;
    let effective = effective_entry(sources, request, &entry).await?;
    let address = reading(effective.as_ref());
    if !selection.accepts(Some(&settings), &address, &profile) {
        return Ok(McpSignInEntryReading::Changed);
    }
    let owner_client_secret = if let Some(effective) = effective.as_ref()
        && matches!(address, McpServerAddressReading::Declared(_))
        && selection.reads_secret()
    {
        read_claude_owner_client_secret(sources, &request.binding, &entry, effective).await?
    } else {
        None
    };
    Ok(McpSignInEntryReading::Selected(Box::new(McpSignInEntry {
        profile,
        address,
        callback: None,
        owner_client_secret,
    })))
}

impl SignInEntry {
    /// Bind the exact entry to the inventory read before any substitution.
    /// The client registration still uses Claude's plugin placeholders.
    pub(super) fn into_sign_in(
        self,
        binding: &McpServerBindingRef,
    ) -> Result<(Entry, McpServerSignInSettings), DriverError> {
        let Self::Declared(declared) = &self else {
            return Err(NoPersonServerEntry {
                binding: binding.clone(),
            }
            .into());
        };
        let url = declared
            .entry
            .get(URL_MEMBER)
            .and_then(Value::as_str)
            .ok_or_else(|| NoPersonServerEntry {
                binding: binding.clone(),
            })?;
        let endpoint = McpSignInEndpoint::declared(url)?;
        let entry = self.into_sign_in_values(binding)?;
        let settings = entry
            .get(OAUTH_MEMBER)
            .and_then(|oauth| ClaudeOAuthMember::deserialize(oauth).ok())
            .unwrap_or_default()
            .read_sign_in(endpoint)
            .0;
        Ok((entry, settings))
    }

    /// Fill plugin paths for an entry Claude Code will receive outside its plugin.
    pub(super) fn into_sign_in_values(
        self,
        binding: &McpServerBindingRef,
    ) -> Result<Entry, DriverError> {
        let Self::Declared(declared) = self else {
            return Err(NoPersonServerEntry {
                binding: binding.clone(),
            }
            .into());
        };
        let entry = match declared.plugin_folders {
            Some(folders) => fill_entry_plugin_placeholders(
                declared.entry,
                &ClaudePluginPlaceholders::new(&folders, None),
            ),
            None => declared.entry,
        };
        match entry {
            Value::Object(entry) => Ok(entry),
            _ => Err(NoPersonServerEntry {
                binding: binding.clone(),
            }
            .into()),
        }
    }
}

pub(super) fn profile(
    sources: &ClaudeMcpSignInSources<'_>,
    settings: &McpServerSignInSettings,
) -> Result<Sha256Hex, DriverError> {
    use crate::account::credentials::{
        claude_credential_folder, claude_keychain_account, claude_keychain_service,
        credential_folder,
    };
    let environment = &sources.storage_environment;
    let folder = match &sources.guest {
        Some(guest) => credential_folder(&guest.environment, sidekicks_platforms::PathRules::Posix)
            .map(|folder| guest.host_path(&folder)),
        None => claude_credential_folder(environment),
    };
    let keychain =
        (sources.guest.is_none() && sources.driver.credentials.has_keychain()).then(|| {
            (
                claude_keychain_service(environment),
                claude_keychain_account(environment),
            )
        });
    McpSignInSelection::profile(
        (
            &sources.person.person_config,
            &sources.plugin_home,
            folder,
            keychain,
        ),
        Some(settings),
    )
}

pub(super) fn requires_report(entry: &Entry) -> bool {
    entry
        .get(URL_MEMBER)
        .and_then(Value::as_str)
        .is_some_and(|url| url.contains("${"))
        || entry
            .get(HEADERS_MEMBER)
            .and_then(Value::as_object)
            .is_some_and(|headers| {
                headers
                    .values()
                    .any(|value| value.as_str().is_some_and(|text| text.contains("${")))
            })
}

fn reading(entry: Option<&Entry>) -> McpServerAddressReading {
    entry
        .and_then(|entry| entry.get(URL_MEMBER))
        .and_then(Value::as_str)
        .and_then(McpServerAddress::new)
        .map_or(
            McpServerAddressReading::Unreadable,
            McpServerAddressReading::Declared,
        )
}

pub(super) fn reported_entry(
    reply: &ClaudeMcpStatusReply,
    name: &McpServerName,
    entry: &Entry,
    managed_file: bool,
) -> Option<Entry> {
    let mut matches = reply
        .servers
        .as_ref()?
        .0
        .iter()
        .filter(|row| row.name.as_deref() == Some(name.as_str()));
    let row = matches.next()?;
    let from_selected_file = if managed_file {
        crate::mcp::organization::is_organization_row(row)
    } else {
        row.origin() == Some("dynamic")
    };
    if !from_selected_file {
        return None;
    }
    let config = row.config.as_ref()?;
    if matches.next().is_some()
        || normalize_transport_type(config.transport.as_deref())
            != normalize_transport_type(entry.get("type").and_then(Value::as_str))
    {
        return None;
    }
    let (address, headers) = config.sign_in_endpoint()?;
    let declared = entry.get(URL_MEMBER)?.as_str()?;
    if !declared.contains("${") && !names_server_at(declared, &address) {
        return None;
    }
    let mut effective = entry.clone();
    effective.insert(
        URL_MEMBER.to_owned(),
        Value::String(address.as_str().to_owned()),
    );
    if let Some(headers) = headers {
        let headers: Entry = serde_json::from_str(headers.get()).ok()?;
        if headers
            .values()
            .any(|v| v.as_str().is_none_or(|text| text.contains("${")))
        {
            return None;
        }
        effective.insert(HEADERS_MEMBER.to_owned(), Value::Object(headers));
    } else if entry
        .get(HEADERS_MEMBER)
        .and_then(Value::as_object)
        .is_some_and(|headers| !headers.is_empty())
    {
        return None;
    }
    Some(effective)
}

pub(super) async fn effective_entry(
    sources: &ClaudeMcpSignInSources<'_>,
    request: &McpServerAddressRead,
    entry: &Entry,
) -> Result<Option<Entry>, DriverError> {
    if !remote(entry) {
        return Ok(None);
    }
    if !requires_report(entry) {
        return Ok(Some(entry.clone()));
    }
    if shadowed(sources, request) {
        return Ok(None);
    }
    let name = request.binding.server_name();
    let mut servers = Map::new();
    servers.insert(name.as_str().to_owned(), Value::Object(entry.clone()));
    let reply = report(sources, request, &servers).await?;
    Ok(reported_entry(
        &reply,
        name,
        entry,
        sources.managed_mcp_servers.is_some(),
    ))
}

// A deployed MCP file disables injected entries. Never answer for a personal entry
// using a different server with the same name from the deployment.
fn shadowed(sources: &ClaudeMcpSignInSources<'_>, request: &McpServerAddressRead) -> bool {
    sources.managed_mcp_servers.is_some()
        && !matches!(request.binding, McpServerBindingRef::Managed { .. })
}

fn remote(entry: &Entry) -> bool {
    matches!(
        normalize_transport_type(entry.get("type").and_then(Value::as_str)),
        Some(HTTP_TYPE | SSE_TYPE)
    ) && entry.get(URL_MEMBER).is_some_and(Value::is_string)
}

async fn report(
    sources: &ClaudeMcpSignInSources<'_>,
    request: &McpServerAddressRead,
    servers: &Entry,
) -> Result<ClaudeMcpStatusReply, DriverError> {
    // Inventory and sign-out need only the effective transport. Do not copy
    // executable helpers, OAuth material or other entry metadata into this read.
    let mut transports = servers.clone();
    for entry in transports.values_mut().filter_map(Value::as_object_mut) {
        entry.retain(|key, _| matches!(key.as_str(), "type" | URL_MEMBER | HEADERS_MEMBER));
    }
    let prepared = folder::prepare(sources, request, &transports).await?;
    let process = sources
        .driver
        .starts
        .start_mcp_sign_in(prepared.start)
        .await?;
    let reply = crate::mcp::loads::read_probe_load(
        &*process.channel,
        None,
        request.provider_account_id.clone(),
    )
    .await;
    process.channel.close().await;
    drop(prepared.keychain);
    prepared
        .folder
        .remove()
        .await
        .map_err(crate::lifecycle::internal)?;
    reply.map(|(_, reply)| reply)
}

/// Batch independent entries from one authorized account, environment and installation.
/// A repeated name requires another file so neither declaration can shadow the other.
pub(crate) async fn read_claude_server_addresses(
    driver: &ClaudeDriver,
    requests: Vec<McpServerAddressRead>,
) -> Vec<Result<McpServerAddressReading, DriverError>> {
    let mut readings: Vec<_> = (0..requests.len())
        .map(|_| Ok(McpServerAddressReading::Unreadable))
        .collect();
    let mut remaining: Vec<_> = requests.iter().enumerate().rev().collect();
    while let Some((index, first)) = remaining.pop() {
        let mut names = std::collections::HashSet::from([first.binding.server_name()]);
        let mut group = vec![(index, first)];
        remaining.retain(|&(i, next)| {
            if binding_distribution(&next.binding) == binding_distribution(&first.binding)
                && next.provider_account_id == first.provider_account_id
                && next.every_project_rows == first.every_project_rows
                && next.project_rows == first.project_rows
                && names.insert(next.binding.server_name())
            {
                group.push((i, next));
                false
            } else {
                true
            }
        });
        let sources = match driver
            .sign_in_sources(&first.binding, first.provider_account_id.as_ref())
            .await
        {
            Ok(sources) => sources,
            Err(error) => {
                let failure = Arc::new(error);
                for (i, _) in group {
                    readings[i] = Err(DriverError::shared(&failure))
                }
                continue;
            }
        };
        let mut entries = ClaudeServerEntryReader::new(&sources.person, &sources.plugin_home);
        let mut servers = Map::new();
        let mut pending = Vec::new();
        for (i, request) in group {
            let binding = &request.binding;
            let result = read_sign_in_entry(
                &sources,
                &mut entries,
                binding,
                request.provider_account_id.as_ref(),
            )
            .await;
            if matches!(result, Ok(SignInEntry::ListedOnly)) {
                continue;
            }
            match result.and_then(|entry| entry.into_sign_in_values(binding)) {
                Err(error) => readings[i] = Err(error),
                Ok(entry) if !remote(&entry) => {
                    readings[i] = Err(NoPersonServerEntry {
                        binding: binding.clone(),
                    }
                    .into())
                }
                Ok(entry) if requires_report(&entry) => {
                    if shadowed(&sources, request) {
                        continue;
                    }
                    let name = binding.server_name();
                    servers.insert(name.as_str().to_owned(), Value::Object(entry));
                    pending.push((i, name));
                }
                Ok(entry) => readings[i] = Ok(reading(Some(&entry))),
            }
        }
        if !pending.is_empty() {
            let reply = report(&sources, first, &servers).await.map_err(Arc::new);
            for (i, name) in pending {
                readings[i] = reply.as_ref().map_err(DriverError::shared).map(|reply| {
                    let effective = servers
                        .get(name.as_str())
                        .and_then(Value::as_object)
                        .and_then(|entry| {
                            reported_entry(
                                reply,
                                name,
                                entry,
                                sources.managed_mcp_servers.is_some(),
                            )
                        });
                    reading(effective.as_ref())
                });
            }
        }
    }
    readings
}
