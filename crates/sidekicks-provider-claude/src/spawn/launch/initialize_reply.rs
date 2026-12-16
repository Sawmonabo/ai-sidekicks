//! What an `initialize` reply declares about the process: the models it offers, their effort levels
//! and which run in auto mode, its output styles and the one it runs with, its fast mode, the
//! commands it lists and the agents it offers. The reply is untrusted, so each member is read
//! leniently and a row naming no value is skipped.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_provider::driver::contract::known_names::ProviderAgent;
use sidekicks_provider::lenient_json::{LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::record_readers::filter_non_empty;

use crate::session::transport::declarations::{
    ClaudeFastModeDeclaration, ClaudeInitializeDeclaration, ClaudeOfferedModel,
};

#[derive(Default, Deserialize)]
struct InitializeReply {
    #[serde(default, deserialize_with = "read_lenient")]
    sandbox_enabled: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    current_permission_mode: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    models: Option<LenientList<ModelRow>>,
    #[serde(default, deserialize_with = "read_lenient")]
    available_output_styles: Option<LenientList<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    output_style: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    fast_mode_state: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    fast_mode_disabled_reason: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    commands: Option<LenientList<CommandRow>>,
    #[serde(default, deserialize_with = "read_lenient")]
    agents: Option<LenientList<AgentRow>>,
}

#[derive(Deserialize)]
struct ModelRow {
    #[serde(default, deserialize_with = "read_lenient")]
    value: Option<String>,
    #[serde(rename = "resolvedModel", default, deserialize_with = "read_lenient")]
    resolved_model: Option<String>,
    #[serde(rename = "displayName", default, deserialize_with = "read_lenient")]
    display_name: Option<String>,
    #[serde(
        rename = "supportsAutoMode",
        default,
        deserialize_with = "read_lenient"
    )]
    supports_auto_mode: Option<bool>,
    #[serde(flatten)]
    effort: ClaudeModelEffort,
}

/// A model row's effort axis, as the `initialize` reply and the model catalog both read it: the
/// two members are read leniently, and a level that is not text is skipped.
#[derive(Deserialize)]
pub(crate) struct ClaudeModelEffort {
    #[serde(rename = "supportsEffort", default, deserialize_with = "read_lenient")]
    supports_effort: Option<bool>,
    #[serde(
        rename = "supportedEffortLevels",
        default,
        deserialize_with = "read_lenient"
    )]
    supported_effort_levels: Option<LenientList<String>>,
}

#[derive(Deserialize)]
struct CommandRow {
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
    #[serde(rename = "argumentHint", default, deserialize_with = "read_lenient")]
    argument_hint: Option<String>,
}

#[derive(Deserialize)]
struct AgentRow {
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
}

/// One command an `initialize` reply lists: its name, and its description and argument hint where
/// the reply gives non-empty ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeListedCommand {
    /// The name, without its `/`.
    pub(crate) name: String,
    /// What it does.
    pub(crate) description: Option<String>,
    /// What follows the name.
    pub(crate) argument_hint: Option<String>,
}

lenient_object!(ModelRow, CommandRow, AgentRow);

/// What `reply` declares about the process's models, styles, fast mode, commands and agents.
pub(crate) fn read_claude_initialize_declaration(
    reply: Option<&RawValue>,
) -> ClaudeInitializeDeclaration {
    let reply = read_reply(reply);
    let mut models = Vec::new();
    let mut auto_mode_models = HashSet::new();
    for row in reply.models.map_or_default(|models| models.0) {
        let Some(value) = filter_non_empty(row.value) else {
            continue;
        };
        let resolved_model = filter_non_empty(row.resolved_model);
        if row.supports_auto_mode == Some(true) {
            auto_mode_models.insert(value.clone());
            auto_mode_models.extend(resolved_model.clone());
        }
        models.push(ClaudeOfferedModel {
            value,
            resolved_model,
            display_name: filter_non_empty(row.display_name),
            effort_levels: row.effort.into_levels(),
        });
    }
    ClaudeInitializeDeclaration {
        sandbox_enabled: reply.sandbox_enabled,
        current_permission_mode: reply
            .current_permission_mode
            .and_then(|mode| mode.parse().ok()),
        fast_mode: ClaudeFastModeDeclaration {
            fast_mode_state: filter_non_empty(reply.fast_mode_state),
            fast_mode_disabled_reason: filter_non_empty(reply.fast_mode_disabled_reason),
        },
        models,
        auto_mode_models,
        output_styles: reply
            .available_output_styles
            .map_or_default(|styles| styles.0),
        output_style: filter_non_empty(reply.output_style),
        commands: command_names(reply.commands),
        agents: read_listed_agents(reply.agents),
    }
}
impl ClaudeModelEffort {
    /// The levels the model takes, `None` when it has no effort axis: it says it takes no effort,
    /// or lists no level.
    pub(crate) fn into_levels(self) -> Option<Vec<String>> {
        self.supported_effort_levels
            .map(|levels| levels.0)
            .filter(|levels| self.supports_effort != Some(false) && !levels.is_empty())
    }
}

fn read_reply(reply: Option<&RawValue>) -> InitializeReply {
    reply
        .and_then(|reply| serde_json::from_str(reply.get()).ok())
        .unwrap_or_default()
}

// The agents a reply's `agents` member offers, in its order, a row naming no agent skipped and an
// empty description read as none.
fn read_listed_agents(agents: Option<LenientList<AgentRow>>) -> Vec<ProviderAgent> {
    agents
        .map_or_default(|agents| agents.0)
        .into_iter()
        .filter_map(|agent| {
            Some(ProviderAgent {
                name: filter_non_empty(agent.name)?,
                description: filter_non_empty(agent.description),
            })
        })
        .collect()
}

/// An omitted list leaves the current commands alone. An explicit empty list clears them.
pub(crate) fn read_reloaded_commands(reply: Option<&RawValue>) -> Option<Vec<String>> {
    read_reply(reply)
        .commands
        .map(|commands| command_names(Some(commands)))
}

fn command_names(commands: Option<LenientList<CommandRow>>) -> Vec<String> {
    listed_command_rows(commands)
        .into_iter()
        .map(|command| command.name)
        .collect()
}

/// The commands `reply` lists, in its order, a row naming no command skipped.
pub(crate) fn read_claude_listed_command_rows(
    reply: Option<&RawValue>,
) -> Vec<ClaudeListedCommand> {
    listed_command_rows(read_reply(reply).commands)
}

// The commands a reply's `commands` member lists, in its order, a row naming no command skipped.
fn listed_command_rows(commands: Option<LenientList<CommandRow>>) -> Vec<ClaudeListedCommand> {
    commands
        .map_or_default(|commands| commands.0)
        .into_iter()
        .filter_map(|command| {
            Some(ClaudeListedCommand {
                name: filter_non_empty(command.name)?,
                description: filter_non_empty(command.description),
                argument_hint: filter_non_empty(command.argument_hint),
            })
        })
        .collect()
}
