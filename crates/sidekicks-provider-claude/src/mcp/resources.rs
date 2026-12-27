//! How the daemon reaches one of a Claude Code session's servers to list what it offers and read a
//! resource, since Claude Code lists and reads a server's resources to no one but its model: the
//! binding the session serves the name from, its entry read from the person's own config for this
//! call alone and filled as Claude Code fills it on load, and the session process's environment
//! and folder a program server starts in. A server whose entry signs in itself or fetches its
//! headers from a program is the provider's to reach, never the daemon's.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceProgram, McpResourceReadSource, McpResourceSource, McpResourceTarget,
    McpServerLaunch, McpServerReach, not_a_session_server,
};

use crate::lifecycle::ClaudeDriver;
use crate::mcp::config::ClaudeServerEntryReader;
use crate::mcp::sent_entry::{SentEntry, compose_sent_entry, is_signed_in_by_provider};
use crate::session::transport::control::ClaudeToolServerEntry;

impl ClaudeDriver {
    /// How the daemon reaches `server_name`, a server `session_id`'s live process runs, to list
    /// its resources: `Reach`, or `SignedInByProvider` for an entry whose credentials Claude Code
    /// makes itself. Refused `mcp.server.notRunning` for a name the session does not run, and
    /// `provider.unavailable` for an entry the daemon has no way to reach.
    pub(crate) async fn list_mcp_resources(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> Result<McpResourceSource, DriverError> {
        Ok(
            match self.reach_session_server(session_id, server_name).await? {
                Some(target) => McpResourceSource::Reach(Box::new(target)),
                None => McpResourceSource::SignedInByProvider,
            },
        )
    }

    /// How the daemon reaches `server_name`, a server `session_id`'s live process runs, to read
    /// one of its resources: the list's own reach. Fails as the list does.
    pub(crate) async fn read_mcp_resource(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> Result<McpResourceReadSource, DriverError> {
        Ok(
            match self.reach_session_server(session_id, server_name).await? {
                Some(target) => McpResourceReadSource::Reach(Box::new(target)),
                None => McpResourceReadSource::SignedInByProvider,
            },
        )
    }

    // How the daemon reaches `server_name`: by its entry as the person's config holds it now, its
    // variables and a plugin's placeholders filled from the process's environment as Claude Code
    // fills them, a program in the process's own environment and folder with the entry's values
    // over them, or an address with its headers, beside the binding it is served from; `None` for
    // an entry whose credentials Claude Code makes itself. Refused as the list is.
    async fn reach_session_server(
        &self,
        session_id: SessionId,
        server_name: McpServerName,
    ) -> Result<Option<McpResourceTarget>, DriverError> {
        let live = self.parts()?.run_start.live_session(session_id)?;
        let binding = live
            .mcp_binding(&server_name)
            .and_then(|(binding, enabled)| enabled.then_some(binding))
            .ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
        if let Some(reach) = live.fronted_reach(&server_name) {
            return Ok(Some(McpResourceTarget {
                binding,
                reach,
                program: None,
            }));
        }
        let grant = live.resource_program_grant(&server_name, &binding);
        let sandboxed = matches!(grant, Some((PermissionLevel::Sandboxed, _)));
        let launch = McpServerLaunch {
            sandboxed,
            guest: live.spawn_bound_legs.guest.clone(),
            binding: binding.clone(),
            root_folder: None,
            entry_revision: None,
            working_folder: live.spawn_bound_legs.working_directory.clone(),
            environment: live.spawn_bound_legs.spawn_environment.clone(),
        };
        let Some(reach) = self.read_reach(launch).await? else {
            return Ok(None);
        };
        let program = if matches!(reach, McpServerReach::Stdio { .. }) {
            let (_, current) = grant
                .filter(|(_, current)| current())
                .ok_or_else(|| DriverError::from(not_a_session_server(&server_name)))?;
            let sandbox = if sandboxed {
                let policy = self
                    .resource_sandbox(&live)
                    .await
                    .map_err(|error| DriverError::Internal(error.into()))?;
                if !current() {
                    return Err(not_a_session_server(&server_name).into());
                }
                Some(policy)
            } else {
                None
            };
            Some(McpResourceProgram { current, sandbox })
        } else {
            None
        };
        Ok(Some(McpResourceTarget {
            binding,
            reach,
            program,
        }))
    }

    /// The same entry and variable expansion a live session uses, also for a workflow
    /// session which has not needed an agent process.
    pub(crate) async fn reach_tool_server(
        &self,
        launch: McpServerLaunch,
    ) -> Result<McpServerReach, DriverError> {
        self.read_reach(launch).await?.ok_or_else(|| {
            DriverError::from(DomainError::new(
                "The provider manages this tool server's credentials.",
                RefusalCode::ProviderUnavailable,
            ))
        })
    }

    async fn read_reach(
        &self,
        launch: McpServerLaunch,
    ) -> Result<Option<McpServerReach>, DriverError> {
        let McpServerLaunch {
            guest,
            binding,
            working_folder,
            environment,
            ..
        } = launch;
        let server_name = binding.server_name();
        let (person, plugin_home) = self.mcp_config_in(guest.as_deref()).await?;
        let declared = ClaudeServerEntryReader::new(&person, &plugin_home)
            .read(&binding)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .filter(|declared| declared.entry.is_object())
            .ok_or_else(|| DriverError::from(not_a_session_server(server_name)))?;
        if is_signed_in_by_provider(&declared.entry) {
            return Ok(None);
        }
        let unreachable = |words: &str| {
            DriverError::from(DomainError::new(
                format!("{} {words}", server_name.as_str()),
                RefusalCode::ProviderUnavailable,
            ))
        };
        let project = working_folder.to_string_lossy().into_owned();
        let reach = match compose_sent_entry(declared, &environment, Some(project)) {
            SentEntry::Sent(ClaudeToolServerEntry::Stdio { command, args, env }) => {
                McpServerReach::Stdio {
                    startup_timeout: None,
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
                    startup_timeout: None,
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
        Ok(Some(reach))
    }
}
