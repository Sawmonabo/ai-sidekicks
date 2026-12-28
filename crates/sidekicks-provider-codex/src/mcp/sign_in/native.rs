//! A native sign-in runs in the selected account. The ephemeral conversation lets Codex
//! apply project settings and the plugin's own OAuth behavior without exposing credentials.

use std::path::PathBuf;
use std::sync::Arc;

use futures::{FutureExt as _, future::BoxFuture};
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpNativeSignIn, NoPersonServerEntry, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::mcp_server::address::{McpSignInEndpoint, names_server_at};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;

use super::{CodexServerEntryReader, run_login};
use crate::config_read::read_codex_config;
use crate::lifecycle::CodexDriver;
use crate::lifecycle::naming::compose_quiet_thread_config;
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
            let guest = self
                .registry
                .mcp_guest(&request.binding, Some(&account))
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
        endpoint: McpSignInEndpoint,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let guest = self
                .registry
                .mcp_guest(&binding, Some(&provider_account_id))
                .await?;
            let folder = self.mcp_folder(&binding, guest.as_ref());
            let mut reader =
                CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder)
                    .for_session(guest.clone());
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
            if McpSignInEndpoint::of(&address)? != endpoint {
                return Err(unreported_identity().into());
            }
            let account = &provider_account_id;
            self.registry
                .read_on_account_home(account, guest.as_ref(), |service| async move {
                    crate::mcp::policy::check_native_account(&service, account).await?;
                    crate::mcp::inspection::logout(
                        &service,
                        account,
                        &folder,
                        binding.server_name(),
                        &CodexServerTransport::Url(address),
                    )
                    .await
                })
                .await?;
            self.registry
                .mcp_observations
                .forget_account(&provider_account_id);
            Ok(())
        }
        .boxed()
    }
}

/// The settings and account a native request must still own when the login starts.
pub(super) struct NativeLogin {
    pub(super) folder: PathBuf,
    pub(super) config: Map<String, Value>,
    pub(super) account: ProviderAccountId,
}

impl CodexDriver {
    async fn sign_in_probe(
        &self,
        service: &Arc<CodexService>,
        request: &ProviderSignInTakeoverRequest,
    ) -> Result<NativeLogin, DriverError> {
        let binding = &request.binding;
        let name = binding.server_name().as_str();
        let folder = self.mcp_folder(binding, service.dependencies().guest.as_ref());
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
            let installed = crate::plugins::InstalledCatalog::new(&connection)
                .servers(&[&folder])
                .await?;
            let servers = server_entries(&service.home().codex_home, &installed).await;
            let selected = servers
                .declarations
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
            let mut loaded = CodexLoadedServers::of_read(
                read_codex_config::<Value>(&connection, Some(&folder), true).await?,
            );
            if !loaded.admit_sign_in(selected, &servers) {
                return Err(missing());
            }
            loaded.apply_plugin_switches(&mut config);
        } else {
            let mut reader =
                CodexServerEntryReader::new(&self.registry, &self.project_rules.home_folder)
                    .for_session(service.dependencies().guest.clone());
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
        Ok(NativeLogin {
            folder,
            config,
            account: request.provider_account_id.clone(),
        })
    }
}
