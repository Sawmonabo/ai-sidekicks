//! The tool servers of a provider whose sessions load the person's own servers themselves and
//! switch one for the whole project: the list a session shows, from the provider's own report,
//! and the switch a click moves, which the provider keeps for the project, not the session; in a
//! session in no project, a chat, the switch is the session's own.

use std::path::PathBuf;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::mcp::server::requests::McpLiveApplicationResult;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;

use crate::driver::contract::error::DriverError;
use crate::driver::mcp_server::write::{McpConfigSelection, McpServerObserved};

/// One server a session's process last reported, as its binding keeps it while no process runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedToolServer {
    /// The server's name, as the provider reported it.
    pub server_name: McpServerName,
    /// The declaration this process reported, when the report named its source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<McpServerBindingRef>,
    /// Its last status; `None` where the provider reported it switched off.
    pub status: Option<McpServerStatus>,
    /// The provider's own words on why it is not working, sanitized, where it failed or waits
    /// for a sign-in and gave any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ComposedText>,
}

/// One row of a session's list: a server, its status and whether it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectToolServer {
    /// The server's name, as the provider reported it.
    pub server_name: McpServerName,
    /// The declaration this process reported, when the report named its source.
    pub binding: Option<McpServerBindingRef>,
    /// Its status; `unknown` for a server switched off.
    pub status: McpServerStatus,
    /// The provider's own words on why it is not working, where it is on and gave any.
    pub reason: Option<ComposedText>,
    /// Whether it is on.
    pub enabled: bool,
}

/// Where a session's switch of a tool server is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionToolServerFolder {
    /// The project's, in the provider's own config for the project of the working folder.
    Project(PathBuf),
    /// The session's own, in a chat: the servers the person switched off in it, as the daemon's
    /// record of the chat keeps them, which each later start of the chat carries.
    Chat(Vec<McpServerName>),
}

/// The list and switch of a provider whose switch of a tool server is the project's.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
pub trait ProjectMcpServers: Send + Sync {
    /// The servers `session_id` shows: its live process's last report, each on unless the
    /// provider reported it switched off; else `kept`, the servers its binding kept from its last
    /// report, each on unless the provider's own config switches it off for the project of
    /// `folder`, or in a chat unless the chat's record holds it off; `None` where neither is, or
    /// where only `kept` is and no folder is in place. Fails as the provider's config cannot be
    /// read.
    fn read(
        &self,
        session_id: SessionId,
        folder: Option<SessionToolServerFolder>,
        kept: Option<Vec<ReportedToolServer>>,
    ) -> BoxFuture<'_, Result<Option<Vec<ProjectToolServer>>, DriverError>>;

    /// Switches `server_name` on or off. For the project of a [`SessionToolServerFolder::Project`]
    /// folder, which every later session of the project starts with: in `session_id`'s live
    /// process at once, then in the provider's own config, read back; with no process, in the
    /// config alone. A config write that does not land puts the live process back and fails with
    /// the provider's own words where it gave any. In a chat, whose record the daemon has already
    /// written, in its live process alone, and nothing where none runs. Fails too as the live
    /// process refuses the switch.
    fn switch(
        &self,
        session_id: SessionId,
        folder: SessionToolServerFolder,
        server_name: McpServerName,
        enabled: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Reads this project's switch and the provider profile that owns it. The
    /// mutation receipt uses both to settle a write whose answer did not arrive.
    /// Fails when the provider cannot read the project configuration.
    fn observe_config_switch(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
    ) -> BoxFuture<'_, Result<McpServerObserved, DriverError>>;

    /// Switches `binding`'s server on or off in the provider's own config for the project of
    /// `working_folder`, read back, which every session of the project started later takes; a
    /// running session keeps what it has. Fails with the provider's own words where the switch
    /// did not land, if the selection changed, or as the config cannot be read.
    fn switch_in_config(
        &self,
        binding: McpServerBindingRef,
        working_folder: PathBuf,
        selection: McpConfigSelection,
        enabled: bool,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// The name the provider reports `binding`'s server under in a session's list.
    fn reported_server_name(&self, binding: &McpServerBindingRef) -> String;

    /// Carries `binding`'s `On for runs` switch, already kept by the daemon, to every live session
    /// using that binding. Reports each affected leg, including those needing a new process.
    /// A session's own switch can still keep the server off.
    fn switch_for_runs(
        &self,
        binding: McpServerBindingRef,
        enabled: bool,
    ) -> BoxFuture<'_, Vec<McpLiveApplicationResult>>;
}
