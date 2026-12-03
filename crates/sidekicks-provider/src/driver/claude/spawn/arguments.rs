//! The command line a Claude Code session process starts with: stream-json both ways with the
//! person's messages replayed, every permission prompt sent to the daemon, the level's permission
//! mode, the session's model, and how the conversation starts, with none of the person's settings
//! files loaded for a process pre-approved nothing. No tool server is named on it: the daemon's
//! servers ride Claude Code's in-process route, named at `initialize`. Its settings document is
//! named by the launcher, by its file's path alone.

use std::path::Path;

use serde_json::{Map, Value};

use crate::driver::claude::session::transport::control::ClaudePermissionMode;
use crate::driver::claude::spawn::system_prompt::claude_appended_system_prompt_arguments;
use crate::driver::session_control::SubagentPolicy;

/// The flag that has Claude Code load no MCP server but those its command line names; under an
/// administrator's MCP file it makes Claude Code exit at start instead.
pub(crate) const CLAUDE_NO_MCP_SERVERS: &str = "--strict-mcp-config";

/// The flag that names the settings document Claude Code loads over the person's own settings, a
/// path or the document inline.
pub(crate) const CLAUDE_SETTINGS_FLAG: &str = "--settings";

/// How a spawn's conversation starts: a new one, a resume of one, one kept nowhere (a throwaway
/// copy of a conversation or a new one), or a fork at one message.
pub(crate) enum ClaudeConversationStart {
    /// A new conversation under the id the daemon chose.
    New {
        /// The conversation's id.
        provider_session_id: String,
    },
    /// A conversation Claude Code keeps no file of: a one-turn copy of `resume_handle`'s, or a new
    /// one where there is none.
    Unkept {
        /// The conversation copied.
        resume_handle: Option<String>,
    },
    /// A resume of an existing conversation.
    Resume {
        /// The conversation resumed.
        resume_handle: String,
    },
    /// A fork of a conversation at one message, the successor of a rewind, which discards the turn
    /// of one prompt.
    Fork {
        /// The conversation forked.
        resume_handle: String,
        /// The id the fork is pinned to, so the transport knows it before any turn.
        forked_provider_session_id: String,
        /// The entry the fork keeps the conversation up to.
        resume_at_message_uuid: String,
        /// The prompt whose turn the fork discards; Claude Code refuses the fork where that range
        /// holds anything else.
        dropped_turn_prompt_uuid: String,
    },
}

/// What one spawn's command line is composed from.
pub(crate) struct ClaudeArgumentsRequest<'a> {
    /// The session's model.
    pub(crate) model: &'a str,
    /// The mode the process runs in, as `--permission-mode` names it.
    pub(crate) permission_mode: ClaudePermissionMode,
    /// The session's output schema.
    pub(crate) output_schema: Option<&'a Map<String, Value>>,
    /// The session's helper policy; with helpers off the helper tool is not offered at all.
    pub(crate) subagent_policy: Option<&'a SubagentPolicy>,
    /// The session's step bound, `None` where it sets none.
    pub(crate) step_bound: Option<u32>,
    /// Whether a readable `managed-mcp.json` sits in the managed settings folder, under which
    /// Claude Code exits at startup when told to load only the servers it is given.
    pub(crate) has_managed_mcp_file: bool,
    /// How the conversation starts.
    pub(crate) conversation: ClaudeConversationStart,
    /// The socket the process listens on for other sessions' messages, which the daemon chose;
    /// `None` leaves Claude Code its own.
    pub(crate) messaging_socket: Option<&'a Path>,
    /// Whether Claude Code loads the person's user, project and local settings files; the managed
    /// settings load either way.
    pub(crate) loads_settings_files: bool,
}

/// The arguments after the executable. No budget cap, background run, auto-mode opt-in, prompt
/// opt-out or tool-server file is ever passed.
pub(crate) fn compose_claude_arguments(request: &ClaudeArgumentsRequest<'_>) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        // Streams each response as `stream_event` frames, so its text is stored as it is written.
        "--include-partial-messages",
        // Sends every permission prompt to the daemon as `can_use_tool`; it is also what offers the
        // question tool to a headless process.
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
    ]
    .map(str::to_owned)
    .into();
    arguments.push(<&str>::from(request.permission_mode).to_owned());
    arguments.push("--model".to_owned());
    arguments.push(request.model.to_owned());
    arguments.extend(claude_appended_system_prompt_arguments().map(str::to_owned));
    arguments.extend(
        conversation_arguments(&request.conversation)
            .into_iter()
            .map(str::to_owned),
    );
    // Loads no MCP file of the person's own. A deployed managed file already keeps them out, and
    // under it this flag makes Claude Code exit at startup.
    if !request.has_managed_mcp_file {
        arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
    }
    if let Some(schema) = request.output_schema {
        arguments.push("--json-schema".to_owned());
        arguments.push(serde_json::to_string(schema).expect("a JSON object always serializes"));
    }
    // The wire names the helper tool `Agent` while `system/init` advertises it as `Task`.
    if matches!(request.subagent_policy, Some(SubagentPolicy::Disabled {})) {
        arguments.extend(["--disallowedTools", "Agent", "Task"].map(str::to_owned));
    }
    // The daemon counts the steps and stops the run at its bound itself; Claude Code's own limit,
    // one higher, is only the backstop.
    if let Some(bound) = request.step_bound {
        arguments.push("--max-turns".to_owned());
        arguments.push((u64::from(bound) + 1).to_string());
    }
    // Pins the socket, with no fallback, so the daemon's inbox knows where to pass a message to
    // before the process writes anything.
    if let Some(socket) = request.messaging_socket {
        arguments.push("--messaging-socket-path".to_owned());
        arguments.push(socket.display().to_string());
    }
    // An empty list loads none of the person's files, so none of their allow rules applies.
    if !request.loads_settings_files {
        arguments.extend(["--setting-sources", ""].map(str::to_owned));
    }
    arguments
}

fn conversation_arguments(conversation: &ClaudeConversationStart) -> Vec<&str> {
    match conversation {
        ClaudeConversationStart::New {
            provider_session_id,
        } => vec!["--session-id", provider_session_id.as_str()],
        ClaudeConversationStart::Resume { resume_handle } => {
            vec!["--resume", resume_handle.as_str()]
        }
        ClaudeConversationStart::Unkept {
            resume_handle: None,
        } => vec!["--no-session-persistence"],
        ClaudeConversationStart::Unkept {
            resume_handle: Some(resume_handle),
        } => vec![
            "--resume",
            resume_handle.as_str(),
            "--fork-session",
            "--no-session-persistence",
        ],
        ClaudeConversationStart::Fork {
            resume_handle,
            forked_provider_session_id,
            resume_at_message_uuid,
            dropped_turn_prompt_uuid,
        } => vec![
            "--resume",
            resume_handle.as_str(),
            "--fork-session",
            "--session-id",
            forked_provider_session_id.as_str(),
            "--resume-session-at",
            resume_at_message_uuid.as_str(),
            "--resume-drops-turn",
            dropped_turn_prompt_uuid.as_str(),
        ],
    }
}
