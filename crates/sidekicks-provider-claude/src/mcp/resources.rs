//! Claude Code's widget read does not list or read general attachments. Use the session's
//! shared connection or a private copy of the same native server. Claude Code keeps any
//! credentials it obtains through its own sign-in or header helper.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::driver::commands::McpConnectionOrigin;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceRead, McpResourceReadSource, McpResourceTarget, McpServerLaunch, McpServerReach,
    not_a_session_server,
};

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeDriver;
use crate::mcp::config::{
    ClaudeDeclaredEntry, ClaudeServerEntryReader, HTTP_TYPE, OAUTH_MEMBER, normalize_transport_type,
};
use crate::mcp::organization::read_managed_mcp_servers;
use crate::mcp::sent_entry::{SentEntry, compose_sent_entry, is_signed_in_by_provider};
use crate::mcp::timeouts::{ClaudeMcpTimeouts, declared_timeout};
use crate::session::account_servers::ClaudeAccountReadAsk;
use crate::session::mcp_server_readings::ClaudeResourceDeclaration;
use crate::session::transport::control::ClaudeToolServerEntry;

impl ClaudeDriver {
    /// A Claude attachment needs the daemon listing's origin. A native URI from another
    /// provider cannot authorize a new connection.
    pub(crate) async fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        selection: McpResourceRead,
    ) -> Result<McpResourceReadSource, DriverError> {
        let McpResourceRead::Listed(origin) = selection else {
            return Err(not_a_session_server(&server_name).into());
        };
        let target = self
            .reach_session_server(session_id, server_name, Some(origin))
            .await?;
        Ok(match target {
            Some(target) => McpResourceReadSource::Reach(Box::new(target)),
            None => McpResourceReadSource::SignedInByProvider,
        })
    }

    /// Listing and reading use the same live binding. Return `None` when Claude Code
    /// supplies its own credentials. A private connection uses this process's
    /// environment and folder to expand the current declaration.
    pub(crate) async fn reach_session_server(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
        selected: Option<McpConnectionOrigin>,
    ) -> Result<Option<McpResourceTarget>, DriverError> {
        let live = self.parts()?.run_start.live_session(session_id)?;
        let binding = live
            .mcp_binding(&server_name)
            .and_then(|(binding, enabled)| enabled.then_some(binding))
            .ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        if let Some(target) = live.fronted_resource(&server_name, &binding)? {
            return Ok(Some(target));
        }
        let grant = live.resource_grant(&server_name, &binding);
        let launch = McpServerLaunch {
            sandboxed: false,
            provider_account_id: Some(live.admitted_provider_account_id()),
            guest: live.spawn_bound_legs.guest.clone(),
            binding: binding.clone(),
            root_folder: None,
            entry_revision: None,
            working_folder: live.spawn_bound_legs.working_directory.clone(),
            environment: live.spawn_bound_legs.spawn_environment.clone(),
        };
        let Some(declared) = self.read_declaration(&launch).await? else {
            return Ok(None);
        };
        let declaration = ClaudeResourceDeclaration::of(&declared)
            .ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        let reach = Self::compose_reach(launch, live.mcp_timeouts(), declared, false)?;
        let access = grant
            .and_then(|grant| grant.authorize(&reach, declaration, selected.as_ref()))
            .ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        Ok(Some(McpResourceTarget {
            binding,
            reach,
            access,
        }))
    }

    /// The same entry and variable expansion a live session uses, also for a workflow
    /// session which has not needed an agent process.
    pub(crate) async fn reach_tool_server(
        &self,
        launch: McpServerLaunch,
    ) -> Result<McpServerReach, DriverError> {
        let mut requires_sign_in = false;
        let declared = if matches!(launch.binding, McpServerBindingRef::Managed { .. }) {
            let mut declared = self.managed_workflow_entry(&launch).await?;
            // Only the app's grant can authorize this private OAuth connection.
            // Never forward client settings, secrets or a header command.
            if normalize_transport_type(declared.entry.get("type").and_then(|value| value.as_str()))
                == Some(HTTP_TYPE)
                && let Some(entry) = declared.entry.as_object_mut()
                && entry
                    .get(OAUTH_MEMBER)
                    .is_some_and(|value| value.is_object())
            {
                entry.remove(OAUTH_MEMBER);
                requires_sign_in = true;
            }
            (!is_signed_in_by_provider(&declared.entry)).then_some(declared)
        } else {
            self.read_declaration(&launch).await?
        }
        .ok_or_else(|| {
            DriverError::from(DomainError::new(
                "The provider manages this tool server's credentials.",
                RefusalCode::ProviderUnavailable,
            ))
        })?;
        Self::compose_reach(
            launch,
            ClaudeMcpTimeouts::default(),
            declared,
            requires_sign_in,
        )
    }

    async fn managed_workflow_entry(
        &self,
        launch: &McpServerLaunch,
    ) -> Result<ClaudeDeclaredEntry, DriverError> {
        let name = launch.binding.server_name();
        let unavailable = || DriverError::from(not_a_session_server(name));
        let account = launch
            .provider_account_id
            .as_ref()
            .ok_or_else(unavailable)?;
        let revision = launch.entry_revision.ok_or_else(unavailable)?;
        let report = self
            .account_servers
            .read(account, ClaudeAccountReadAsk::List)
            .await
            .map_err(|error| DriverError::shared(&error))?;
        let folder = match &launch.guest {
            Some(guest) => guest
                .managed_settings
                .as_ref()
                .map(|folder| guest.host_path(folder)),
            None => DESCRIPTOR.managed_settings_folder(),
        };
        let file = read_managed_mcp_servers(folder.as_deref()).await;
        if let Some(guest) = &launch.guest {
            let root = launch.root_folder.as_deref().ok_or_else(unavailable)?;
            let working = launch.working_folder.as_path();
            for folder in std::iter::once(root).chain((working != root).then_some(working)) {
                let load = self
                    .sources
                    .mcp_loads
                    .at_root(Some(&guest.place), folder, account)
                    .ok_or_else(unavailable)?;
                if load.managed_revision(&launch.binding, file.as_ref()) != Some(revision) {
                    return Err(unavailable());
                }
            }
        }
        report
            .organization
            .loaded_entry(name, file.as_ref())
            .filter(|entry| entry.revision() == Some(revision))
            .and_then(|entry| entry.declaration())
            .ok_or_else(unavailable)
    }

    async fn read_declaration(
        &self,
        launch: &McpServerLaunch,
    ) -> Result<Option<ClaudeDeclaredEntry>, DriverError> {
        let (person, plugin_home) = self.mcp_config_in(launch.guest.as_deref()).await?;
        let declared = ClaudeServerEntryReader::new(&person, &plugin_home)
            .read(&launch.binding)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .filter(|declared| declared.entry.is_object())
            .ok_or_else(|| DriverError::from(not_a_session_server(launch.binding.server_name())))?;
        Ok((!is_signed_in_by_provider(&declared.entry)).then_some(declared))
    }

    fn compose_reach(
        launch: McpServerLaunch,
        timeouts: ClaudeMcpTimeouts,
        declared: ClaudeDeclaredEntry,
        requires_sign_in: bool,
    ) -> Result<McpServerReach, DriverError> {
        let McpServerLaunch {
            guest,
            binding,
            working_folder,
            environment,
            ..
        } = launch;
        let server_name = binding.server_name();
        let unreachable = |words: &str| {
            DriverError::from(DomainError::new(
                format!("{} {words}", server_name.as_str()),
                RefusalCode::ProviderUnavailable,
            ))
        };
        let project = working_folder.to_string_lossy().into_owned();
        let rules = guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix);
        let timeouts = timeouts.with_environment(&environment, rules);
        let timeout = declared_timeout(&declared.entry);
        let reach = match compose_sent_entry(declared, &environment, Some(project)) {
            SentEntry::Sent(ClaudeToolServerEntry::Stdio { command, args, env }) => {
                McpServerReach::Stdio {
                    startup_timeout: timeouts.startup,
                    tool_timeout: timeouts.stdio(timeout),
                    sandbox_profiles: Vec::new(),
                    distribution: guest.map(|guest| guest.place.clone()),
                    program: command,
                    arguments: args,
                    process_environment: environment,
                    server_environment: env.into_iter().collect(),
                    working_folder: Some(working_folder),
                }
            }
            SentEntry::Sent(ClaudeToolServerEntry::Http { url, headers }) => {
                McpServerReach::Address {
                    requires_sign_in,
                    startup_timeout: timeouts.startup,
                    tool_timeout: timeouts.http(timeout),
                    distribution: guest.map(|guest| guest.place.clone()),
                    address: McpServerAddress::new(&url).ok_or_else(|| {
                        unreachable("is declared at an address that does not read")
                    })?,
                    headers: headers.into_iter().collect(),
                }
            }
            SentEntry::Sent(ClaudeToolServerEntry::Sse { .. }) => {
                return Err(unreachable(
                    "is reached over server-sent events, which the daemon cannot read",
                ));
            }
            SentEntry::Sent(ClaudeToolServerEntry::Sdk { .. }) | SentEntry::Unsendable => {
                return Err(unreachable("is declared in a form the daemon cannot reach"));
            }
        };
        Ok(reach)
    }
}
