//! The sign-in to an MCP server through Claude Code's own client, in a folder the daemon makes
//! for the sign-in, the reads of the whole address a server's entry declares and of the secret of
//! the client its owner issued, and the removal of the folders a stopped daemon's sign-ins left.

use std::path::Path;
use std::sync::Arc;

use secrecy::SecretString;
use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressRead, McpServerAddressReading, McpSignInEntryReading, ProviderSignInTakeover,
    ProviderSignInTakeoverRequest,
};

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::mcp::organization::read_managed_mcp_servers;
use crate::mcp::sign_in::address::read_claude_server_addresses;
use crate::mcp::sign_in::owner_client_secret::read_claude_owner_client_secret;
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
        mut request: ProviderSignInTakeoverRequest,
    ) -> Result<ProviderSignInTakeover, DriverError> {
        let every_project_rows = std::mem::take(&mut request.every_project_rows);
        let project_rows = std::mem::take(&mut request.project_rows);
        sign_in_with_claude_client(
            &*self.starts,
            self.sign_in_sources().await?,
            |folder| self.sign_in_environment(folder, &every_project_rows, &project_rows),
            request,
        )
        .await
    }

    /// Reads the whole address each of `requests`' server entries declares, in their order, its
    /// variables filled as a Claude Code process fills them: from the base environment with its
    /// request's environment rows over it, the names that process withholds withheld, and no home
    /// of the daemon's set; the administrator's MCP file and each of the person's files are read
    /// once for the batch. Each reading fails as its environment's composition or its entry's read
    /// fails.
    pub(crate) async fn read_mcp_server_addresses(
        &self,
        requests: Vec<McpServerAddressRead>,
    ) -> Vec<Result<McpServerAddressReading, DriverError>> {
        let sources = match self.sign_in_sources().await {
            Ok(sources) => sources,
            Err(error) => {
                let failure = Arc::new(error);
                return requests
                    .into_iter()
                    .map(|_| Err(DriverError::shared(&failure)))
                    .collect();
            }
        };
        read_claude_server_addresses(&sources, requests, |request| {
            self.sources
                .environment_without_home(&request.every_project_rows, &request.project_rows)
        })
        .await
    }

    /// Reads the secret of the client the owner of `request`'s server issued, as Claude Code reads
    /// it: from the entry's helper or member, else the person's own credentials, the entry and the
    /// helper filled from the environment its address is read with. Fails as that environment's
    /// composition, the entry's read, the credentials' read or the helper fails.
    pub(crate) async fn read_mcp_owner_client_secret(
        &self,
        request: McpServerAddressRead,
    ) -> Result<Option<SecretString>, DriverError> {
        let environment = self
            .sources
            .environment_without_home(&request.every_project_rows, &request.project_rows)?;
        read_claude_owner_client_secret(
            &self.sign_in_sources().await?,
            &self.credentials,
            &self.sources.spawner,
            &request,
            &environment,
        )
        .await
    }

    /// Reads what a sign-in to `request`'s server reads from its entry, the administrator's MCP
    /// file and the person's files read once, in the environment its address is read with: the
    /// whole address as [`Self::read_mcp_server_addresses`] reads it; no callback, since Claude
    /// Code's declaration names its whole callback; and, where `is_owner_client_secret_read`, the
    /// secret as [`Self::read_mcp_owner_client_secret`] reads it. Fails as either read fails.
    pub(crate) async fn read_mcp_sign_in_entry(
        &self,
        request: McpServerAddressRead,
        is_owner_client_secret_read: bool,
    ) -> Result<McpSignInEntryReading, DriverError> {
        let environment = self
            .sources
            .environment_without_home(&request.every_project_rows, &request.project_rows)?;
        let sources = self.sign_in_sources().await?;
        let address = read_claude_server_addresses(&sources, vec![request.clone()], |_request| {
            Ok(environment.clone())
        })
        .await
        .pop()
        .expect("one reading per request")?;
        let owner_client_secret = if is_owner_client_secret_read {
            read_claude_owner_client_secret(
                &sources,
                &self.credentials,
                &self.sources.spawner,
                &request,
                &environment,
            )
            .await?
        } else {
            None
        };
        Ok(McpSignInEntryReading {
            address,
            callback: None,
            owner_client_secret,
        })
    }

    /// Removes the folders, and their keychain items, of MCP sign-ins a stopped daemon left, each
    /// item's account read from the folder's record. Fails as the folders' removal fails.
    pub(crate) async fn remove_left_sign_in_folders(&self) -> Result<(), DriverError> {
        remove_left_claude_sign_ins(&self.credentials, &self.sources.data_folder, |folder| {
            self.sign_in_environment(folder, &[], &[])
        })
        .await
    }

    // Where an MCP sign-in reads its server's entry and saved sign-in, the administrator's MCP file
    // and settings files read from the system's managed settings folder.
    async fn sign_in_sources(&self) -> Result<ClaudeMcpSignInSources<'_>, DriverError> {
        let folder = DESCRIPTOR.managed_settings_folder();
        let managed_mcp_servers = read_managed_mcp_servers(folder.as_deref()).await;
        Ok(ClaudeMcpSignInSources {
            administrator_settings_folder: folder,
            ..self.sign_in_sources_for(managed_mcp_servers).await?
        })
    }

    /// Where an MCP sign-in reads its server's entry and saved sign-in: the person's files as the
    /// base environment places them, the terminal config folder, and `managed_mcp_servers`, the servers of
    /// the administrator's MCP file, `None` where none is deployed, with no managed settings
    /// folder.
    pub(crate) async fn sign_in_sources_for(
        &self,
        managed_mcp_servers: Option<Map<String, Value>>,
    ) -> Result<ClaudeMcpSignInSources<'_>, DriverError> {
        let (person, plugin_home) = self.mcp_config_in(None).await?;
        Ok(ClaudeMcpSignInSources {
            person,
            plugin_home,
            managed_mcp_servers,
            administrator_settings_folder: None,
            data_folder: &self.sources.data_folder,
            account_servers: &self.account_servers,
            credentials: &self.credentials,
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
