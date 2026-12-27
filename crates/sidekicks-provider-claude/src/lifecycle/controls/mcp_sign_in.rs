//! The sign-in to an MCP server through Claude Code's own client, in a folder the daemon makes
//! for the sign-in, the reads of the whole address a server's entry declares and of the secret of
//! the client its owner issued, and the removal of the folders a stopped daemon's sign-ins left.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading, McpSignInSelection,
    ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};

use sidekicks_provider::driver::mcp_server::read::binding_distribution;
use sidekicks_provider::wsl::{GuestTarget, account_guest};

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::mcp::organization::read_managed_mcp_servers;
use crate::mcp::sign_in::address::read_claude_server_addresses;
use crate::mcp::sign_in::{
    ClaudeMcpSignInSources, remove_left_claude_sign_ins, sign_in_with_claude_client,
};
use crate::spawn::environment::ClaudeProcessHome;

impl ClaudeDriver {
    /// Signs in to `request`'s server through Claude Code's own client, in a process whose config
    /// and credential folders are one the daemon makes for the sign-in and deletes after, started
    /// with `request`'s environment rows as a session's process is. Fails as the sign-in through
    /// Claude Code fails.
    pub(crate) async fn sign_in_with_own_client(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> Result<ProviderSignInTakeover, DriverError> {
        let sources = self
            .sign_in_sources(&request.binding, Some(&request.provider_account_id))
            .await?;
        sign_in_with_claude_client(sources, request).await
    }

    /// Resolve each root against its own running installation, in the caller's order.
    pub(crate) async fn read_mcp_server_addresses(
        &self,
        requests: Vec<McpServerAddressRead>,
    ) -> Vec<Result<McpServerAddressReading, DriverError>> {
        read_claude_server_addresses(self, requests).await
    }

    /// Resolve the entry once, then check its authority before reading an owner secret.
    pub(crate) async fn read_mcp_sign_in_entry(
        &self,
        request: McpServerAddressRead,
        selection: McpSignInSelection,
    ) -> Result<McpSignInEntryReading, DriverError> {
        let sources = self
            .sign_in_sources(&request.binding, request.provider_account_id.as_ref())
            .await?;
        crate::mcp::sign_in::address::read_selected(&sources, &request, selection).await
    }

    /// Removes the folders, and their keychain items, of MCP sign-ins a stopped daemon left, each
    /// item's account read from the folder's record. Fails as the folders' removal fails.
    pub(crate) async fn remove_left_sign_in_folders(&self) -> Result<(), DriverError> {
        remove_left_claude_sign_ins(&self.credentials, &self.sources.data_folder, |folder| {
            self.sign_in_environment(folder, &[], &[])
        })
        .await
    }

    /// The exact profile declaring this binding. An address read cannot start a distribution.
    pub(crate) async fn sign_in_sources(
        &self,
        binding: &sidekicks_contracts::mcp::server::McpServerBindingRef,
        account: Option<&sidekicks_contracts::provider::account::record::ProviderAccountId>,
    ) -> Result<ClaudeMcpSignInSources<'_>, DriverError> {
        let guest = match binding_distribution(binding) {
            Some(place) => Some(
                account_guest(
                    &self.sources.spawner,
                    &self.sources.command_search,
                    &DESCRIPTOR,
                    GuestTarget::Running(place),
                    account.map(|id| (id, self.sources.ports.provider_account_registry.as_ref())),
                )
                .await?,
            ),
            None => None,
        };
        let folder = match &guest {
            Some(guest) => guest
                .managed_settings
                .as_ref()
                .map(|dir| guest.host_path(dir)),
            None => DESCRIPTOR.managed_settings_folder(),
        };
        let managed = read_managed_mcp_servers(folder.as_deref()).await;
        Ok(ClaudeMcpSignInSources {
            administrator_settings_folder: folder,
            ..self.sign_in_sources_for(managed, guest).await?
        })
    }

    /// Read the installation's config and plugins without crossing to a host profile.
    pub(crate) async fn sign_in_sources_for(
        &self,
        managed_mcp_servers: Option<Map<String, Value>>,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
    ) -> Result<ClaudeMcpSignInSources<'_>, DriverError> {
        let (person, plugin_home) = self.mcp_config_in(guest.as_deref()).await?;
        Ok(ClaudeMcpSignInSources {
            person,
            plugin_home,
            managed_mcp_servers,
            administrator_settings_folder: None,
            driver: self,
            storage_environment: self.sources.base_environment.snapshot(),
            guest,
        })
    }

    /// The environment of an MCP sign-in's process on its own `folder`, with the environment rows
    /// given, which also names the keychain item the process files the sign-in under. Fails as
    /// the environment's composition fails.
    pub(crate) fn sign_in_environment(
        &self,
        folder: &Path,
        every_project_rows: &[EnvironmentRow],
        project_rows: &[EnvironmentRow],
    ) -> Result<Vec<(String, String)>, DriverError> {
        self.sources.process_environment(
            ClaudeProcessHome::Throwaway { folder },
            every_project_rows,
            project_rows,
        )
    }
}
