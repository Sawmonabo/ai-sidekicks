//! The commands and agents of a session at rest, read from a process that keeps nothing, started in
//! the session's folder on its account and offered the session's helpers: its `initialize` reply
//! lists the commands, skills and agents, with no model turn run. The session's own tool servers
//! are not loaded, so their prompts are not in it. The person's hooks are off, and their own MCP
//! files are loaded only where an administrator's MCP file is present, since the flag that skips
//! them makes Claude Code exit at start there.

use std::path::PathBuf;

use sidekicks_contracts::provider::account::record::ProviderAccountId;

use crate::driver::claude::spawn::arguments::CLAUDE_NO_MCP_SERVERS;
use crate::driver::claude::spawn::launch::control_only::{
    ClaudeShortProcess, compose_claude_control_only_arguments,
};
use crate::driver::claude::spawn::launch::initialize_reply::{
    ClaudeListedCommand, read_claude_initialize_declaration, read_claude_listed_command_rows,
};
use crate::driver::claude::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::driver::contract::known_names::ProviderAgent;
use crate::driver::session_control::SubagentDefinition;
use crate::spawned_version::ResolvedProviderExecutable;

/// What one resting session's `initialize` reply lists: its commands and the agents it offers, each
/// in the reply's order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeSessionListing {
    /// The commands and skills.
    pub(crate) commands: Vec<ClaudeListedCommand>,
    /// The agents, the session's helpers among them.
    pub(crate) agents: Vec<ProviderAgent>,
}

// The read's command line: a process that keeps nothing, loading no MCP file of the person's unless
// an administrator's MCP file is present, under which the flag makes Claude Code exit at start.
fn compose_claude_command_read_arguments(has_managed_mcp_file: bool) -> Vec<String> {
    let mut arguments = compose_claude_control_only_arguments(None);
    if !has_managed_mcp_file {
        arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
    }
    arguments
}

/// Reads the commands and agents a session in `working_directory` on `provider_account_id`'s
/// account lists, from a process that keeps nothing sent `initialize` alone, offering
/// `definitions` as its agents, and then closed. Every hook of the person's is off, so a
/// `SessionStart` hook never runs on a palette read. Fails as the start or `initialize` does.
pub(crate) async fn read_claude_session_listing(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    working_directory: PathBuf,
    provider_account_id: ProviderAccountId,
    has_managed_mcp_file: bool,
    definitions: &[SubagentDefinition],
) -> Result<ClaudeSessionListing, ClaudeLaunchError> {
    let short = ClaudeShortProcess::start(
        launcher,
        executable,
        compose_claude_command_read_arguments(has_managed_mcp_file),
        working_directory,
        Some(provider_account_id),
        None,
        true,
    )
    .await?;
    // Sent first and alone, so its wait for the command load is cut short by no other request.
    let reply = short.initialize_offering(definitions).await;
    short.close().await;
    let reply = reply?;
    Ok(ClaudeSessionListing {
        commands: read_claude_listed_command_rows(reply.as_deref()),
        agents: read_claude_initialize_declaration(reply.as_deref()).agents,
    })
}
