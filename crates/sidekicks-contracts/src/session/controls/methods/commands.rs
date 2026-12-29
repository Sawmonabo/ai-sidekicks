//! The composer’s provider commands, command responses and tool-server prompts.

use crate::mcp::server::McpServerName;
use crate::provider::driver::commands::{
    McpConnectionOrigin, ProviderCommandEntry, ProviderPromptArgument, ProviderPromptInvocation,
};
use crate::session::id::SessionId;
use crate::wire::record::Record;
use crate::wire::text::{ComposedText, FreeFormText};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Reads a published prompt on the session's existing server connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMcpPromptReadRequest {
    /// The session the composer is in.
    pub session_id: SessionId,
    /// The connection and registration the person selected.
    pub origin: McpConnectionOrigin,
    /// The server that published the prompt.
    pub server_name: McpServerName,
    /// Its prompt's name.
    pub name: ComposedText,
    /// Named arguments as declared by the server.
    pub arguments: Record<String, String>,
}

/// The returned text for the person to edit before sending.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMcpPromptReadResponse {
    /// The prompt's text blocks, in order.
    pub text: ComposedText,
}

/// One prompt a working tool server publishes, listed under the server's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionServerPrompt {
    /// How the composer invokes this prompt.
    pub invocation: ProviderPromptInvocation,
    /// The named inputs to a prompt read.
    pub arguments: Vec<ProviderPromptArgument>,
    /// The server.
    pub server_name: McpServerName,
    /// The prompt's name.
    pub name: ComposedText,
    /// Its title, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub title: Option<ComposedText>,
    /// Its description, where the server gives one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ComposedText")]
    pub description: Option<ComposedText>,
}

/// A typed command the session's provider can apply without a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionProviderCommandRequest {
    /// The session to change.
    pub session_id: SessionId,
    /// The whole command, including the slash.
    pub text: FreeFormText<{ usize::MAX }>,
}

/// A value offered for a provider command, in the order supplied by the provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionCommandChoice {
    /// What to display.
    pub label: String,
    /// The complete command to submit on selection.
    pub command: String,
    /// Whether this is the session’s current choice.
    pub selected: bool,
}

/// Whether the provider handled this line without starting a conversation turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "status", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum SessionCommandAnswer {
    /// Send the original text as a message.
    NotAnswered {},
    /// Open the provider’s picker without changing the session.
    Choose {
        /// The choices to show.
        choices: Vec<SessionCommandChoice>,
    },
    /// Apply a provider setting through its corresponding composer control.
    ApplyControl {
        /// The control’s primary slash word.
        word: String,
        /// The exact argument supplied by the person.
        value: String,
    },
    /// The command ran.
    Answered {
        /// The driver's answer for display beside the draft, absent if there is nothing to show.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "String")]
        line: Option<String>,
    },
}

/// The `/` list's provider half: the live process's slash commands, or while none runs the list
/// read at rest, as its provider publishes them, and each working server's prompts. It is sent
/// whole on every change: a new process, the provider's own list-changed push, a server coming up
/// or going down.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionProviderCommandList {
    /// The session.
    pub session_id: SessionId,
    /// Whether a skill's exact name occupies the same slash namespace as a command.
    pub skills_use_slash: bool,
    /// The provider's commands.
    pub commands: Vec<ProviderCommandEntry>,
    /// The working servers' prompts.
    pub server_prompts: Vec<SessionServerPrompt>,
}
