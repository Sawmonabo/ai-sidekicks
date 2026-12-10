//! The delete of Claude Code conversations by the Agent SDK's own `deleteSession`, run under bun
//! against one config folder: each call removes the conversation's file from the first project
//! folder holding it, with its folder there, and records the delete as Claude Code does.

use std::ffi::OsString;
use std::path::PathBuf;

use sidekicks_platforms::Spawner;
use tokio_util::task::TaskTracker;

use super::call::{
    AGENT_SDK_CALL_DEADLINE, AGENT_SDK_CALL_OUTPUT_BOUND, AgentSdkCall, AgentSdkReady,
    AgentSdkRunError, agent_sdk_script, run_agent_sdk_call,
};

// Deletes each conversation its inputs name, one after another, so two calls for one id never
// race for the same file.
const DELETE_SCRIPT: &str =
    agent_sdk_script!("for (const sessionId of inputs) { await sdk.deleteSession(sessionId); }");

/// One run of Claude Code's own delete in one config folder.
pub(crate) struct ClaudeConversationDelete {
    /// The config folder whose project folders the SDK searches.
    pub(crate) config_folder: PathBuf,
    /// The environment bun runs in; the SDK's run takes every bun and Node setting out of it.
    pub(crate) environment: Vec<(String, String)>,
    /// The conversations' ids, an id once for each of its files the SDK is to remove.
    pub(crate) conversation_ids: Vec<String>,
}

/// Asks the Agent SDK under `ready`'s bun to delete each of `delete`'s conversations in turn, in
/// one run. Fails as the run does not end within its deadline, and with the SDK's own refusal,
/// in its words, at the first call it refuses.
pub(crate) async fn delete_claude_conversations(
    spawner: &Spawner,
    ready: &AgentSdkReady,
    delete: ClaudeConversationDelete,
) -> Result<(), AgentSdkRunError> {
    let call = AgentSdkCall {
        script: DELETE_SCRIPT,
        config_folder: delete.config_folder,
        inputs: delete
            .conversation_ids
            .into_iter()
            .map(OsString::from)
            .collect(),
        environment: delete.environment,
        deadline: AGENT_SDK_CALL_DEADLINE,
        output_bound: AGENT_SDK_CALL_OUTPUT_BOUND,
    };
    let tree_ends = TaskTracker::new();
    run_agent_sdk_call(spawner, &ready.bun, &ready.module, call, &tree_ends).await?;
    Ok(())
}
