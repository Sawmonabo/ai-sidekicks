//! The palette reads a resting session's commands in its folder on its account.
//! The person's hooks and tools are off. Mandatory MCP configuration still applies.

use std::path::PathBuf;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use crate::spawn::launch::control_only::ClaudeShortProcess;
use crate::spawn::launch::initialize_reply::{
    ClaudeListedCommand, read_claude_initialize_declaration,
};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};

/// Reads commands and skills in declaration order. Fails at startup or initialization.
pub(crate) async fn read_claude_session_listing(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    working_directory: PathBuf,
    provider_account_id: ProviderAccountId,
    pack: &sidekicks_provider::driver::session_pack::SkillPack,
) -> Result<Vec<ClaudeListedCommand>, ClaudeLaunchError> {
    let short = ClaudeShortProcess::start(
        launcher,
        executable,
        launcher
            .compose_isolated_read_arguments(executable, None)
            .await?,
        working_directory,
        Some(provider_account_id),
        None,
        Some(pack),
    )
    .await?;
    // Sent first and alone, so its wait for the command load is cut short by no other request.
    let reply = short.initialize().await;
    short.close().await;
    Ok(read_claude_initialize_declaration(reply?.as_deref())
        .commands
        .map_or_default(|rows| rows.entries))
}
