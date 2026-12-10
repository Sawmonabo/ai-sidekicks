//! A Claude Code conversation's messages as the Agent SDK's own `getSessionMessages` reads them,
//! run under bun against one config folder: the chain Claude Code builds by its parent links, its
//! user and assistant messages oldest first, so a rewind's abandoned branch and a row written late
//! are left out as Claude Code leaves them out.

use std::ffi::OsString;
use std::path::PathBuf;

use serde::Deserialize;
use sidekicks_platforms::Spawner;
use tokio_util::task::TaskTracker;

use super::call::{
    AgentSdkCall, AgentSdkReady, AgentSdkRunError, agent_sdk_script, conversation_read_deadline,
    run_agent_sdk_call,
};

// Prints the messages of the conversation its input names, each as its uuid, its type, whether its
// content holds a tool's result and whether the SDK marks it a row Claude Code wrote itself or a
// compaction's summary.
const SESSION_MESSAGES_SCRIPT: &str = agent_sdk_script!(
    "const [sessionId] = inputs; \
     const messages = await sdk.getSessionMessages(sessionId); \
     process.stdout.write(JSON.stringify(messages.map((message) => { \
       const content = message.message?.content; \
       const hasToolResult = Array.isArray(content) \
         && content.some((block) => block?.type === 'tool_result'); \
       return { uuid: message.uuid, type: message.type, hasToolResult, \
         isMeta: message.isMeta === true, isCompactSummary: message.isCompactSummary === true }; \
     })));"
);

// About 80 bytes a message: room for some two hundred thousand.
const SESSION_MESSAGES_OUTPUT_BOUND: usize = 16 * 1024 * 1024;

/// One message of a conversation as the SDK's read answers it.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeSessionMessage {
    /// The message's uuid, the one a fork keeps a conversation up to.
    pub(crate) uuid: String,
    /// The message's type, `user` or `assistant`.
    #[serde(rename = "type")]
    pub(crate) message_type: String,
    /// Whether the message's content holds a tool's result.
    #[serde(rename = "hasToolResult")]
    pub(crate) has_tool_result: bool,
    /// Whether Claude Code wrote the message itself rather than the person or the model.
    #[serde(rename = "isMeta")]
    pub(crate) is_meta: bool,
    /// Whether the message is a compaction's summary of the turns before it.
    #[serde(rename = "isCompactSummary")]
    pub(crate) is_compact_summary: bool,
}

/// Why the SDK's read answered no messages.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeSessionMessagesError {
    /// bun did not run the read to its end within its deadline, or the SDK refused it.
    #[error("the Agent SDK's read of the conversation answered nothing")]
    Run(#[source] AgentSdkRunError),
    /// bun exited 0 without answering a message list.
    #[error("the Agent SDK's read of the conversation answered no message list")]
    UnreadableAnswer(#[source] serde_json::Error),
}

/// The messages of conversation `conversation_id` in `config_folder`, oldest first, read by the
/// Agent SDK under `ready`'s bun in `environment` within a deadline its file's `file_bytes` set;
/// none for a conversation the folder does not hold. Fails as the run does not end within its deadline, with the SDK's refusal in its own
/// words, and as its answer is no message list.
pub(crate) async fn read_claude_session_messages(
    spawner: &Spawner,
    ready: &AgentSdkReady,
    config_folder: PathBuf,
    environment: Vec<(String, String)>,
    conversation_id: &str,
    file_bytes: u64,
) -> Result<Vec<ClaudeSessionMessage>, ClaudeSessionMessagesError> {
    let call = AgentSdkCall {
        script: SESSION_MESSAGES_SCRIPT,
        config_folder,
        inputs: vec![OsString::from(conversation_id)],
        environment,
        deadline: conversation_read_deadline(file_bytes),
        output_bound: SESSION_MESSAGES_OUTPUT_BOUND,
    };
    let tree_ends = TaskTracker::new();
    let answer = run_agent_sdk_call(spawner, &ready.bun, &ready.module, call, &tree_ends)
        .await
        .map_err(ClaudeSessionMessagesError::Run)?;
    serde_json::from_slice(&answer).map_err(ClaudeSessionMessagesError::UnreadableAnswer)
}
