//! A native sign-in runs in the selected account. The ephemeral conversation lets Codex
//! apply project settings and the plugin's own OAuth behavior without exposing credentials.

use std::path::PathBuf;
use std::sync::Arc;

use futures::{FutureExt as _, future::BoxFuture};
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpNativeSignIn, NoPersonServerEntry, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::mcp_server::address::names_server_at;
use sidekicks_provider::driver::mcp_server::read::binding_distribution;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;

use super::{CodexServerEntryReader, run_login};
use crate::config_read::read_codex_config;
use crate::lifecycle::CodexDriver;
use crate::lifecycle::naming::compose_quiet_thread_config;
use crate::mcp::codex_binding_folder;
use crate::mcp::config::attribution::PLUGINS_KEY;
use crate::mcp::config::plugins::server_entries;
use crate::mcp::config::server_entry::{CodexServerTransport, URL_MEMBER};
use crate::mcp::inspection::unreported_identity;
use crate::mcp::session_table::CodexLoadedServers;
use crate::service::supervisor::CodexService;
use crate::thread::settings::MCP_SERVERS_KEY;

impl McpNativeSignIn for CodexDriver {
    fn sign_in_native(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let account = request.provider_account_id.clone();
            let place = binding_distribution(&request.binding)
                .cloned()
                .map(Place::Wsl);
            let guest = self
                .registry
                .account_guest(place.as_ref(), Some(&account))
                .await?;
            self.registry
                .read_on_account_home(&account, guest.as_ref(), |service| async move {
                    let probe = self.sign_in_probe(&service, &request).await?;
                    run_login(
                        &service,
                        request.binding.server_name(),
                        Some(probe),
                        request.lifetime,
                        request.authorization_url,
                    )
                    .await
                })
                .await?;
            self.registry.mcp_observations.forget_account(&account);
            Ok(())
        }
        .boxed()
    }

    fn sign_out_native(
        &self,
        provider_account_id: ProviderAccountId,
        binding: McpServerBindingRef,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let place = binding_distribution(&binding).cloned().map(Place::Wsl);
            let guest = self
                .registry
                .account_guest(place.as_ref(), Some(&provider_account_id))
                .await?;
            let service = self
                .registry
                .conversation_service(
                    &provider_account_id,
                    crate::service::home::CodexConversationHome::Account,
                    guest,
                )
                .await?;
            let folder = codex_binding_folder(&binding, &self.project_rules.home_folder);
            let mut reader =
                CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder);
            let address = reader
                .read(&binding, Some(&folder))
                .await?
                .and_then(|mut entry| entry.remove(URL_MEMBER))
                .and_then(|address| address.as_str().map(str::to_owned))
                .ok_or_else(|| {
                    DriverError::from(NoPersonServerEntry {
                        binding: binding.clone(),
                    })
                })?;
            crate::mcp::inspection::logout(
                &service,
                &folder,
                binding.server_name(),
                &CodexServerTransport::Url(address),
            )
            .await?;
            self.registry
                .mcp_observations
                .forget_account(&provider_account_id);
            Ok(())
        }
        .boxed()
    }
}

impl CodexDriver {
    async fn sign_in_probe(
        &self,
        service: &Arc<CodexService>,
        request: &ProviderSignInTakeoverRequest,
    ) -> Result<(PathBuf, Map<String, Value>), DriverError> {
        let binding = &request.binding;
        let name = binding.server_name().as_str();
        let folder = codex_binding_folder(binding, &self.project_rules.home_folder);
        let connection = service.connection()?;
        let mut config = compose_quiet_thread_config(&connection, &folder).await?;
        if config
            .get(MCP_SERVERS_KEY)
            .is_some_and(|servers| servers.get(name).is_some())
        {
            // A thread override merges with the account's entry. A different transport must
            // never inherit its headers, OAuth client or stored credential name.
            let loaded = CodexLoadedServers::of_read(
                read_codex_config::<Value>(&connection, Some(&folder), true).await?,
            );
            if !loaded.can_reuse(binding)
                || loaded
                    .entry(name)
                    .and_then(|entry| entry.members().get(URL_MEMBER))
                    .and_then(Value::as_str)
                    != Some(request.server_address.as_str())
            {
                return Err(unreported_identity().into());
            }
        }
        let missing = || {
            DriverError::from(NoPersonServerEntry {
                binding: binding.clone(),
            })
        };
        if matches!(binding, McpServerBindingRef::Plugin { .. }) {
            let installed = crate::plugins::installed_servers(&connection, &[&folder]).await?;
            let servers = server_entries(&service.home().codex_home, &installed).await;
            let selected = servers
                .iter()
                .find(|server| {
                    server.declaration.binding == *binding
                        && server
                            .compose_codex_entry()
                            .get(URL_MEMBER)
                            .and_then(Value::as_str)
                            .is_some_and(|address| {
                                names_server_at(address, &request.server_address)
                            })
                })
                .ok_or_else(missing)?;
            // Keep the plugin identity. A top-level copy would change the redirect mode.
            config.remove("features.plugins");
            let mut loaded = CodexLoadedServers::default();
            loaded.note_plugins(installed);
            loaded.apply_plugin_switches(&mut config);
            config.get_mut(PLUGINS_KEY).ok_or_else(missing)?[&selected.plugin_key]
                [MCP_SERVERS_KEY][name][ENTRY_SWITCH_MEMBER] = Value::Bool(true);
        } else {
            let mut reader =
                CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder);
            let mut entry = reader
                .read(binding, request.root_folder.as_deref())
                .await?
                .filter(|entry| {
                    entry
                        .get(URL_MEMBER)
                        .and_then(Value::as_str)
                        .is_some_and(|address| names_server_at(address, &request.server_address))
                })
                .ok_or_else(missing)?;
            entry.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(true));
            config.entry(MCP_SERVERS_KEY).or_insert_with(|| json!({}))[name] = Value::Object(entry);
        }
        Ok((folder, config))
    }
}
