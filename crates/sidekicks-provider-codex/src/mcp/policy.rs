//! The account and folder where Codex reports a restriction determine which sessions it
//! governs. The source stays in the provider's words, even for a cloud requirement.

use std::path::Path;

use serde_json::Map;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::inventory::{
    McpManagedLayer, McpManagedLayerKind, McpOverrideOrigin,
};
use sidekicks_contracts::mcp::server::policy::{
    McpPolicyKeepOut, McpProviderPolicy, McpProviderPolicyKind,
};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::McpServersReadRequest;

use super::config::server_entry::CodexServerTransport;
use super::config::{CodexMcpConfigReading, server_name_at};
use super::inspection::{Listing, identity, supplemental};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// Reads restrictions on the personal folder and each account in turn. A native sign-in
/// is always read on the selected account, including during a sign-in command.
pub(super) async fn read_reports(
    registry: &CodexServiceRegistry,
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    request: &McpServersReadRequest,
) -> Result<(), CodexError> {
    if reading.declarations.is_empty() && !request.asks_plugin_verdicts {
        return Ok(());
    }
    let accounts = service
        .dependencies()
        .provider_accounts
        .require_port()
        .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
    let selected = match accounts
        .current_account(crate::DESCRIPTOR.provider_id())
        .await
        .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?
    {
        CurrentProviderAccount::Current(account) => Some(account),
        CurrentProviderAccount::NoneRegistered => None,
    };
    let mut ids = request.provider_account_ids.clone();
    if let Some(account) = &selected
        && !ids.contains(account)
    {
        ids.push(account.clone());
    }
    let place = service
        .dependencies()
        .guest
        .as_ref()
        .map(|guest| Place::Wsl(guest.place.clone()));
    report_home(service, reading, request, None, selected.is_none()).await?;
    for account in ids {
        let guest = registry
            .account_guest(place.as_ref(), &account)
            .await
            .map_err(CodexError::Driver)?;
        let account_service = registry
            .conversation_service(
                &account,
                crate::service::home::CodexConversationHome::Account,
                guest,
            )
            .await
            .map_err(CodexError::Driver)?;
        report_home(
            &account_service,
            reading,
            request,
            Some(&account),
            selected.as_ref() == Some(&account),
        )
        .await?;
    }
    Ok(())
}

async fn report_home(
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    request: &McpServersReadRequest,
    account: Option<&ProviderAccountId>,
    selected: bool,
) -> Result<(), CodexError> {
    let home = Listing::read(service, None, Map::new()).await?;
    if account.is_none() && home.requires_identity {
        let cause = home
            .servers
            .iter()
            .find(|server| server.name == home.probe)
            .and_then(|server| server.requirement());
        reading
            .server_policy
            .provider_policies
            .push(McpProviderPolicy {
                provider: crate::DESCRIPTOR.provider_id(),
                policy: McpProviderPolicyKind::ServiceToolsRefused,
                origin: cause.map(|reason| origin(reason, None)),
            });
    }
    apply(service, reading, &home, None, account, selected).await?;
    for root in &request.attached_roots {
        let list = Listing::read(service, Some(Path::new(root.path.as_str())), Map::new()).await?;
        apply(service, reading, &list, Some(root), account, selected).await?;
    }
    Ok(())
}

async fn apply(
    service: &CodexService,
    reading: &mut CodexMcpConfigReading,
    list: &Listing,
    root: Option<&PlacedPath>,
    account: Option<&ProviderAccountId>,
    selected: bool,
) -> Result<(), CodexError> {
    let mut extra = Map::new();
    if list.requires_identity {
        for (binding, transport) in &reading.transports {
            if server_name_at(binding, root).is_some()
                && !matches!(binding, McpServerBindingRef::Plugin { .. })
                && list.named(binding.server_name().as_str()).is_none()
            {
                extra.insert(
                    binding.server_name().as_str().to_owned(),
                    identity(transport),
                );
            }
        }
    }
    let additional = if extra.is_empty() {
        Vec::new()
    } else {
        supplemental(service, extra, None).await?
    };
    for (binding, transport) in &reading.transports {
        let Some(name) = server_name_at(binding, root) else {
            continue;
        };
        let Some(row) = reading
            .declarations
            .iter_mut()
            .find(|row| row.binding == *binding)
        else {
            continue;
        };
        let server = list
            .named(name.as_str())
            .or_else(|| additional.iter().find(|s| s.name == name.as_str()))
            .filter(|server| server.at(transport));
        if account.is_none()
            && matches!(binding, McpServerBindingRef::Plugin { .. })
            && server.is_some_and(|listed| !listed.enabled && listed.requirement().is_none())
            && let Some(source) = reading
                .plugin_switch_origins
                .iter()
                .find(|source| source.binding == *binding && source.root.as_ref() == root)
            && !row.disabled_in.contains(&source.origin)
        {
            row.disabled_in.push(source.origin.clone());
        }
        if selected
            && matches!(transport, CodexServerTransport::Url(_))
            && (matches!(binding, McpServerBindingRef::Plugin { .. }) || list.requires_identity)
            && (root.is_none()
                || matches!(
                    binding,
                    McpServerBindingRef::Local { .. } | McpServerBindingRef::Project { .. }
                ))
        {
            row.native_signed_in = Some(
                account.is_some()
                    && server.is_some_and(|server| {
                        matches!(
                            server.auth_status.as_deref(),
                            Some("o_auth" | "bearer_token")
                        )
                    }),
            );
        }
        let Some(reason) = server.and_then(|server| server.requirement()) else {
            continue;
        };
        if account.is_none() {
            if matches!(
                binding,
                McpServerBindingRef::Local { .. } | McpServerBindingRef::Plugin { .. }
            ) {
                if !reading.refused_when_sent.contains(binding) {
                    reading.refused_when_sent.push(binding.clone());
                }
            } else if let Some(root) = root {
                if let Some(place) = reading.roots.iter_mut().find(|place| place.root == *root) {
                    place.provider_loaded.retain(|loaded| loaded != binding);
                    if !place.kept_out_server_names.contains(name) {
                        place.kept_out_server_names.push(name.clone());
                    }
                }
            } else {
                reading.home_kept_out_server_names.push(name.clone());
            }
        }
        if !row.kept_out_by.iter().any(|cause| {
            cause
                .provider_account_id
                .as_ref()
                .is_none_or(|id| Some(id) == account)
                && cause
                    .project_root
                    .as_ref()
                    .is_none_or(|place| Some(place) == root)
        }) {
            row.kept_out_by.push(McpPolicyKeepOut {
                policy: None,
                origin: Some(origin(reason, account)),
                project_root: root.cloned(),
                provider_account_id: account.cloned(),
            });
        }
    }
    Ok(())
}

fn origin(reason: &str, account: Option<&ProviderAccountId>) -> McpOverrideOrigin {
    McpOverrideOrigin::ManagedLayer(McpManagedLayer {
        managed_layer: if account.is_some() {
            McpManagedLayerKind::OrganizationCloud
        } else {
            McpManagedLayerKind::AdministratorFile
        },
        provider_account_id: account.cloned(),
        disabled_reason: Some(reason.to_owned()),
    })
}
