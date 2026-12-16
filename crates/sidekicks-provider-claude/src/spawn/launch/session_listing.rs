//! The commands and agents of a session at rest, read from a process that keeps nothing, started in
//! the session's folder on its account and offered the session's helpers: its `initialize` reply
//! lists the commands, skills and agents, with no model turn run. The session's own tool servers
//! are not loaded, so their prompts are not in it. The person's hooks are off, and their own MCP
//! files are loaded only where an administrator's MCP file is present, since the flag that skips
//! them makes Claude Code exit at start there.

use std::path::PathBuf;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::known_names::ProviderAgent;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use crate::spawn::arguments::CLAUDE_NO_MCP_SERVERS;
use crate::spawn::launch::control_only::{
    ClaudeShortProcess, compose_claude_control_only_arguments,
};
use crate::spawn::launch::initialize_reply::{
    ClaudeListedCommand, read_claude_initialize_declaration, read_claude_listed_command_rows,
};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};

/// What one resting session's `initialize` reply lists: its commands and the agents it offers, each
/// in the reply's order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeSessionListing {
    /// The commands and skills.
    pub(crate) commands: Vec<ClaudeListedCommand>,
    /// The agents, the session's helpers among them.
    pub(crate) agents: Vec<ProviderAgent>,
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
    pack: &sidekicks_provider::driver::session_pack::SkillPack,
) -> Result<ClaudeSessionListing, ClaudeLaunchError> {
    let short = ClaudeShortProcess::start(
        launcher,
        executable,
        compose_claude_command_read_arguments(has_managed_mcp_file),
        working_directory,
        Some(provider_account_id),
        None,
        Some(pack),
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
// The read's command line: a process that keeps nothing, loading no MCP file of the person's unless
// an administrator's MCP file is present, under which the flag makes Claude Code exit at start.
fn compose_claude_command_read_arguments(has_managed_mcp_file: bool) -> Vec<String> {
    let mut arguments = compose_claude_control_only_arguments(None);
    if !has_managed_mcp_file {
        arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
    }
    arguments
}
