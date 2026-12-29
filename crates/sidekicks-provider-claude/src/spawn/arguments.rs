//! The command line a Claude Code session process starts with: stream-json both ways with the
//! person's messages replayed, every permission prompt sent to the daemon, the level's permission
//! mode, the session's model, how the conversation starts, and the person's own config file of
//! tool servers. The daemon's servers use Claude Code's in-process route at `initialize`. Its
//! settings document and its project's tool servers are named by the launcher, by their files'
//! paths alone.

use std::path::Path;

use serde_json::{Map, Value};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::session_control::{RequestedEffort, SubagentPolicy};

use crate::hooks::registration::CLAUDE_HELPER_TOOL_NAME;
use crate::session::transport::control::ClaudePermissionMode;
use crate::tools::{CLAUDE_BUILT_IN_TOOLS, native_access, native_mcp};

/// The flag that has Claude Code load no MCP server but those its command line names; under an
/// administrator's MCP file it makes Claude Code exit at start instead.
pub(crate) const CLAUDE_NO_MCP_SERVERS: &str = "--strict-mcp-config";

/// An empty built-in list leaves MCP tools available unless denied separately.
pub(crate) const NO_BUILT_IN_TOOLS: [&str; 2] = ["--tools", ""];

/// Deny tools from every server, including those loaded by mandatory policy.
pub(crate) const NO_MCP_TOOLS: [&str; 2] = ["--disallowedTools", "mcp__*"];

const SETTING_SOURCES: &str = "--setting-sources";

/// An empty list keeps all of the person's settings files out of a process.
pub(crate) const NO_SETTING_SOURCES: [&str; 2] = [SETTING_SOURCES, ""];

/// Keep project and local files above a neutral working folder out of an account read.
pub(crate) const USER_SETTING_SOURCES: [&str; 2] = [SETTING_SOURCES, "user"];

/// Ask a persistent process to report its transcript appends.
pub(crate) const SESSION_MIRROR: &str = "--session-mirror";

/// The flag that names a file of MCP servers Claude Code loads beside its own sources; given twice,
/// the later file wins a name both hold.
pub(crate) const CLAUDE_MCP_CONFIG_FLAG: &str = "--mcp-config";

/// The flag that names the settings document Claude Code loads over the person's own settings, a
/// path or the document inline.
pub(crate) const CLAUDE_SETTINGS_FLAG: &str = "--settings";

/// How a spawn's conversation starts: a new one, a resume of one, one kept nowhere (a throwaway
/// copy of a conversation or a new one), or a fork at one message.
#[derive(Clone)]
pub(crate) enum ClaudeConversationStart {
    /// A new conversation under the id the daemon chose.
    New {
        /// The conversation's id.
        provider_session_id: String,
        /// Let Claude Code choose a model in the session's own folder and account.
        use_provider_model: bool,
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
        /// Whether the conversation is a copy just made of another, so Claude Code neither
        /// continues the last turn of the one it was copied from nor runs a tool call a hook
        /// deferred in it.
        is_copy: bool,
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

impl ClaudeConversationStart {
    /// The model argument shared by the launch and its memory check.
    pub(crate) fn launch_model<'a>(&self, requested: &'a str) -> Option<&'a str> {
        (!self.uses_provider_model()).then_some(requested)
    }

    /// Only an unpicked first opening leaves the model to the provider.
    pub(crate) fn uses_provider_model(&self) -> bool {
        matches!(
            self,
            Self::New {
                use_provider_model: true,
                ..
            }
        )
    }
}

/// Which MCP servers a process's command line has Claude Code load beside the daemon's own.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ClaudeToolServerSources<'a> {
    /// An administrator's `managed-mcp.json` is deployed, which decides the servers alone: no flag,
    /// since `--strict-mcp-config` makes Claude Code exit at start under it.
    Managed,
    /// None of the person's: `--strict-mcp-config`, for a process that runs no conversation of the
    /// session's.
    NoneOfThePersons,
    /// The person's own, as Claude Code loads them in the working folder, with their config file
    /// handed over whole where one is given, since a process on an account home never reads it.
    Persons {
        /// The person's own `.claude.json`, where it holds an `mcpServers` object.
        person_config: Option<&'a Path>,
    },
}

/// What one spawn's command line is composed from.
pub(crate) struct ClaudeArgumentsRequest<'a> {
    /// An explicitly selected role in this process's private initialization map.
    pub(crate) main_agent: Option<&'a str>,
    /// Instructions and tool choices frozen when the agent started.
    pub(crate) agent: Option<&'a AgentSettings>,
    /// The model to pass unless the conversation leaves the choice to Claude Code.
    pub(crate) model: &'a str,
    /// The effort the session asked for; a level is passed as `--effort`, the model's default and
    /// `None` as nothing.
    pub(crate) effort: Option<&'a RequestedEffort>,
    /// The mode the process runs in, as `--permission-mode` names it.
    pub(crate) permission_mode: ClaudePermissionMode,
    /// The session's output schema.
    pub(crate) output_schema: Option<&'a Map<String, Value>>,
    /// The session's helper policy; with helpers off the helper tool is not offered at all.
    pub(crate) subagent_policy: Option<&'a SubagentPolicy>,
    /// The session's step bound, `None` where it sets none.
    pub(crate) step_bound: Option<u32>,
    /// Which MCP servers it loads beside the daemon's own.
    pub(crate) tool_servers: ClaudeToolServerSources<'a>,
    /// How the conversation starts.
    pub(crate) conversation: ClaudeConversationStart,
    /// The socket the process listens on for other sessions' messages, which the daemon chose;
    /// `None` leaves Claude Code its own.
    pub(crate) messaging_socket: Option<&'a Path>,
    /// Whether the model is offered any tool, built in or from a tool server.
    pub(crate) offers_tools: bool,
}

/// The arguments after the executable, the person's config file of tool servers the one
/// `--mcp-config` among them. No budget cap, background run, auto-mode opt-in or prompt opt-out is
/// ever passed.
pub(crate) fn compose_claude_arguments(
    request: &ClaudeArgumentsRequest<'_>,
) -> (Vec<String>, Option<Vec<String>>) {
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
    let model = request.conversation.launch_model(request.model);
    add_model_arguments(&mut arguments, model, request.effort);
    if let Some(name) = request.main_agent {
        arguments.push(format!("--agent={name}"));
    } else if let Some(instructions) = request.agent.map(AgentSettings::instructions)
        && !instructions.is_empty()
    {
        arguments.extend([
            "--append-system-prompt".to_owned(),
            instructions.into_owned(),
        ]);
    }
    arguments.extend(
        conversation_arguments(&request.conversation)
            .into_iter()
            .map(str::to_owned),
    );
    match request.tool_servers {
        ClaudeToolServerSources::Managed => {}
        ClaudeToolServerSources::NoneOfThePersons => {
            arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
        }
        ClaudeToolServerSources::Persons { person_config } => {
            if let Some(person_config) = person_config {
                arguments.push(CLAUDE_MCP_CONFIG_FLAG.to_owned());
                arguments.push(person_config.to_string_lossy().into_owned());
            }
        }
    }
    if let Some(schema) = request.output_schema {
        arguments.push("--json-schema".to_owned());
        arguments.push(serde_json::to_string(schema).expect("a JSON object always serializes"));
    }
    let native = request.agent.and_then(native_access);
    let mut disallowed_tools = Vec::new();
    // The wire names the helper tool `Agent` while `system/init` advertises it as `Task`.
    if matches!(request.subagent_policy, Some(SubagentPolicy::Disabled {})) {
        disallowed_tools.extend([CLAUDE_HELPER_TOOL_NAME, "Task"]);
    }
    // `--tools` reaches only the built-in tools, so every tool server's are denied beside them.
    let allowlist = request
        .agent
        .and_then(|agent| agent.tool_allowlist.as_deref());
    let [deny_tools, all_mcp] = NO_MCP_TOOLS;
    let deny_mcp = if !request.offers_tools || matches!(allowlist, Some([])) {
        arguments.extend(NO_BUILT_IN_TOOLS.map(str::to_owned));
        true
    } else if let Some(tools) = allowlist {
        if native.is_some() {
            // Native names belong to this build, including built-ins the picker doesn't
            // yet display. They never become a server grant by elimination.
            let names = tools
                .iter()
                .map(FreeFormText::as_str)
                .filter(|name| {
                    !name.starts_with(sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX)
                })
                .collect::<Vec<_>>();
            if names.is_empty() {
                arguments.extend(NO_BUILT_IN_TOOLS.map(str::to_owned));
            } else {
                arguments.push(format!("--tools={}", names.join(",")));
            }
            !tools.iter().any(|tool| native_mcp(tool.as_str()))
        } else {
            let built_ins = CLAUDE_BUILT_IN_TOOLS
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| tools.iter().any(|tool| tool.as_str() == *name))
                .collect::<Vec<_>>();
            arguments.extend(["--tools".to_owned(), built_ins.join(",")]);
            built_ins.len() == tools.len()
        }
    } else {
        false
    };
    if deny_mcp {
        disallowed_tools.push(all_mcp);
    }
    // Keep native rules out of argv. Send the complete exclusion list together so the
    // provider cannot replace the helper and MCP protections with a later field.
    let private_rules = if let Some(rules) = native
        .and_then(|access| access.disallowed_tools.as_ref())
        .filter(|rules| !rules.is_empty())
    {
        arguments.extend(
            ["--await-initialize", "--initialize-fields=disallowedTools"].map(str::to_owned),
        );
        disallowed_tools.extend(rules.iter().map(BoundedText::as_str));
        Some(disallowed_tools.into_iter().map(str::to_owned).collect())
    } else {
        if !disallowed_tools.is_empty() {
            arguments.push(deny_tools.to_owned());
            arguments.extend(disallowed_tools.into_iter().map(str::to_owned));
        }
        None
    };
    // Preserve the application's one-turn backstop on a run budget. The provider
    // enforces a native file limit exactly, including when no budget was selected.
    let backstop = request.step_bound.map(|bound| u64::from(bound) + 1);
    let max_turns =
        crate::run::helpers::TurnLimit::of(request.agent.and_then(|agent| agent.turn_cap), native)
            .native
            .map(SafeInt::get);
    if let Some(bound) = backstop.into_iter().chain(max_turns).min() {
        arguments.push("--max-turns".to_owned());
        arguments.push(bound.to_string());
    }
    // Pins the socket, with no fallback, so the daemon's inbox knows where to pass a message to
    // before the process writes anything.
    if let Some(socket) = request.messaging_socket {
        arguments.push("--messaging-socket-path".to_owned());
        arguments.push(socket.display().to_string());
    }
    (arguments, private_rules)
}

/// Apply the model and effort independently on a session or its question copy.
pub(super) fn add_model_arguments(
    arguments: &mut Vec<String>,
    model: Option<&str>,
    effort: Option<&RequestedEffort>,
) {
    if let Some(model) = model {
        arguments.extend(["--model".to_owned(), model.to_owned()]);
    }
    // Claude Code checks the level itself and clamps one the model does not take.
    if let Some(RequestedEffort::Level(level)) = effort {
        arguments.extend(["--effort".to_owned(), level.as_str().to_owned()]);
    }
}

/// The arguments that open `conversation` on a process's command line.
pub(crate) fn conversation_arguments(conversation: &ClaudeConversationStart) -> Vec<&str> {
    match conversation {
        ClaudeConversationStart::New {
            provider_session_id,
            ..
        } => vec!["--session-id", provider_session_id.as_str()],
        ClaudeConversationStart::Resume {
            resume_handle,
            is_copy: false,
        } => vec!["--resume", resume_handle.as_str()],
        ClaudeConversationStart::Resume {
            resume_handle,
            is_copy: true,
        } => vec![
            "--resume",
            resume_handle.as_str(),
            "--session-began-as-copy",
            "1",
        ],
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

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_contracts::agent::definition::binding::ProviderToken;
    use sidekicks_provider::driver::session_control::RequestedEffort;

    use super::{
        ClaudeArgumentsRequest, ClaudeConversationStart, ClaudeToolServerSources,
        compose_claude_arguments,
    };
    use crate::session::transport::control::ClaudePermissionMode;

    // Killed by the push dropped, and by one made for the model's default.
    #[rstest]
    #[case::a_level(Some("high"), Some("high"))]
    #[case::the_models_default(Some("auto"), None)]
    #[case::no_effort(None, None)]
    fn a_level_is_passed_as_the_effort_flag(
        #[case] stored: Option<&str>,
        #[case] passed: Option<&str>,
    ) {
        let effort = stored.map(|word| {
            RequestedEffort::from_token(
                ProviderToken::new(word.to_owned()).expect("the word is a token"),
            )
        });

        let (arguments, _) = compose_claude_arguments(&ClaudeArgumentsRequest {
            agent: None,
            main_agent: None,
            model: "claude-opus-4-1",
            effort: effort.as_ref(),
            permission_mode: ClaudePermissionMode::Default,
            output_schema: None,
            subagent_policy: None,
            step_bound: None,
            tool_servers: ClaudeToolServerSources::Managed,
            conversation: ClaudeConversationStart::New {
                provider_session_id: "conversation".to_owned(),
                use_provider_model: false,
            },
            messaging_socket: None,
            offers_tools: true,
        });

        let flag = arguments.iter().position(|argument| argument == "--effort");
        assert_eq!(
            flag.map(|index| arguments[index + 1].as_str()),
            passed,
            "{arguments:?}"
        );
        assert_eq!(
            arguments
                .iter()
                .filter(|argument| *argument == "--effort")
                .count(),
            usize::from(passed.is_some())
        );
    }
}
