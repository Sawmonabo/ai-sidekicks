//! Claude Code's hard tool deadline and its separate silence limit. Keep only the
//! numeric settings from the process reply. An entry's own env is for its child.

use std::time::Duration;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::resources::McpToolTimeout;

use super::config::{ClaudeDeclaredEntry, ClaudePersonConfigFiles, ClaudeServerEntryReader};
use super::organization::read_managed_mcp_servers;
use super::sent_entry::{SentEntry, compose_sent_entry};
use crate::DESCRIPTOR;
use crate::session::settings_file::ClaudeSettingsReadError;
use crate::session::transport::control::ClaudeToolServerEntry;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

const MINIMUM_MS: u64 = 1_000;
const DEFAULT_TOOL_MS: u64 = 100_000_000;
const HTTP_IDLE_MS: u64 = 300_000;
const STDIO_IDLE_MS: u64 = 1_800_000;

/// Overrides the process reads from settings and its inherited environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeMcpTimeouts {
    /// Connection startup override, or the shared 30-second default when absent.
    pub(crate) startup: Option<Duration>,
    tool: Option<u64>,
    idle: Option<u64>,
}

impl ClaudeMcpTimeouts {
    fn read<'a>(value: impl Fn(&str) -> Option<&'a str>) -> Self {
        let milliseconds = |name| value(name)?.trim().parse().ok();
        Self {
            startup: milliseconds("MCP_TIMEOUT").map(Duration::from_millis),
            tool: milliseconds("MCP_TOOL_TIMEOUT"),
            idle: milliseconds("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT"),
        }
    }

    /// Only use settings that Claude Code itself says are effective.
    pub(crate) fn from_settings(settings: &Value) -> Self {
        Self::read(|name| settings.get("env")?.get(name)?.as_str())
    }

    /// Use the environment of the selected host for settings with no override.
    pub(crate) fn with_environment(
        self,
        environment: &[(String, String)],
        rules: PathRules,
    ) -> Self {
        let inherited = Self::read(|name| rules.environment_value(environment, name));
        Self {
            startup: self.startup.or(inherited.startup),
            tool: self.tool.or(inherited.tool),
            idle: self.idle.or(inherited.idle),
        }
    }

    /// The private HTTP connection, including one exposed over the SDK.
    pub(crate) fn http(self, server: Option<u64>) -> McpToolTimeout {
        self.tool_timeout(server, HTTP_IDLE_MS)
    }

    /// A program reached directly on behalf of a workflow.
    pub(crate) fn stdio(self, server: Option<u64>) -> McpToolTimeout {
        self.tool_timeout(server, STDIO_IDLE_MS)
    }

    fn tool_timeout(self, server: Option<u64>, default_idle: u64) -> McpToolTimeout {
        let server = server.filter(|value| *value >= MINIMUM_MS);
        let hard = server
            .or(self.tool)
            .unwrap_or(DEFAULT_TOOL_MS)
            .max(MINIMUM_MS);
        // A server override also raises the idle floor to the hard limit. Only a
        // shorter idle timer can win, and zero disables silence checks altogether.
        let idle = self.idle.unwrap_or(default_idle);
        McpToolTimeout::WallClock {
            limit: Duration::from_millis(hard),
            idle: (server.is_none() && idle != 0 && idle.max(MINIMUM_MS) < hard)
                .then(|| Duration::from_millis(idle.max(MINIMUM_MS))),
        }
    }
}

/// The optional per-server timeout, in milliseconds.
pub(crate) fn declared_timeout(entry: &Value) -> Option<u64> {
    entry.get("timeout")?.as_u64()
}

/// One refresh's file reads for servers whose status omitted their timeout.
pub(crate) struct ClaudeTimeoutDeclarations<'a> {
    legs: &'a ClaudeSpawnBoundLegs,
    personal: Option<ClaudeServerEntryReader<'a>>,
    administrator: Option<Map<String, Value>>,
}

impl<'a> ClaudeTimeoutDeclarations<'a> {
    /// Use only the locations checked at launch, reading each file on demand.
    pub(crate) fn new(
        legs: &'a ClaudeSpawnBoundLegs,
        files: Option<&'a ClaudePersonConfigFiles>,
    ) -> Self {
        Self {
            legs,
            personal: files.and_then(|files| {
                Some(ClaudeServerEntryReader::new(
                    files,
                    files.user_settings.parent()?,
                ))
            }),
            administrator: None,
        }
    }

    /// Managed settings entries carry their timeout directly. For file entries
    /// require both the loaded binding and the same expanded HTTP address.
    pub(crate) async fn read(
        &mut self,
        binding: &McpServerBindingRef,
        address: &str,
    ) -> Result<Option<u64>, ClaudeSettingsReadError> {
        let entry = if let McpServerBindingRef::Managed { server_name, .. } = binding {
            if self.administrator.is_none() {
                let folder = match &self.legs.guest {
                    Some(guest) => guest
                        .managed_settings
                        .as_ref()
                        .map(|dir| guest.host_path(dir)),
                    None => DESCRIPTOR.managed_settings_folder(),
                };
                self.administrator = Some(
                    read_managed_mcp_servers(folder.as_deref())
                        .await
                        .unwrap_or_default(),
                );
            }
            self.administrator
                .as_ref()
                .and_then(|servers| servers.get(server_name.as_str()))
                .map(|entry| ClaudeDeclaredEntry {
                    entry: entry.clone(),
                    plugin_folders: None,
                })
        } else if let Some(reader) = &mut self.personal {
            reader.read(binding).await?
        } else {
            None
        };
        Ok(entry.and_then(|entry| {
            let timeout = declared_timeout(&entry.entry)?;
            let project = self.legs.working_directory.to_string_lossy().into_owned();
            let SentEntry::Sent(ClaudeToolServerEntry::Http { url, .. }) =
                compose_sent_entry(entry, &self.legs.spawn_environment, Some(project))
            else {
                return None;
            };
            (url == address).then_some(timeout)
        }))
    }
}
