//! What an `initialize` reply declares about the process: the models it offers, their effort levels
//! and which run in auto mode, its output styles and the one it runs with, its fast mode, the
//! commands it lists and the agents it offers. The reply is untrusted, so each member is read
//! leniently and a row naming no value is skipped.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::known_names::ProviderAgent;
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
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
    #[serde(default, deserialize_with = "read_command_rows")]
    commands: Option<ClaudeCommandRows>,
    #[serde(default, deserialize_with = "read_lenient")]
    agents: Option<LenientList<AgentRow>>,
}

/// An id, name or effort level accepted by the provider catalog contract.
pub(crate) type CatalogText = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// Validated identically before either launch or the picker can select the first match.
pub(crate) struct ModelRow {
    /// The spelling the provider accepts, required even on a resolved alias.
    pub(crate) value: CatalogText,
    /// An absent resolution leaves the accepted spelling as the identifier.
    pub(crate) resolved_model: Option<CatalogText>,
    /// The picker requires a display name. Initialization can use an unnamed model.
    pub(crate) display_name: Option<CatalogText>,
    /// Availability for this exact model.
    pub(crate) supports_fast_mode: bool,
    supports_auto_mode: bool,
    /// The provider's effort declarations.
    pub(crate) effort: ClaudeModelEffort,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawModelRow {
    #[serde(default, deserialize_with = "read_lenient")]
    value: Option<String>,
    #[serde(default, deserialize_with = "read_member")]
    resolved_model: Option<LenientElement<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    supports_auto_mode: Option<bool>,
    #[serde(default, deserialize_with = "read_member")]
    supports_fast_mode: Option<LenientElement<bool>>,
    #[serde(flatten)]
    effort: ClaudeModelEffort,
}

impl Lenient for ModelRow {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        Ok(RawModelRow::read(deserializer)?.and_then(|row| {
            Some(Self {
                value: catalog_text(row.value)?,
                resolved_model: match row.resolved_model {
                    Some(id) => Some(catalog_text(id.0)?),
                    None => None,
                },
                display_name: catalog_text(row.display_name),
                supports_fast_mode: match row.supports_fast_mode {
                    Some(flag) => flag.0?,
                    None => false,
                },
                supports_auto_mode: row.supports_auto_mode == Some(true),
                effort: row.effort,
            })
        }))
    }
}

fn catalog_text(text: Option<String>) -> Option<CatalogText> {
    text.filter(|text| !text.trim().is_empty())
        .and_then(|text| CatalogText::new(text).ok())
}

/// A model row's effort axis, as the `initialize` reply and the model catalog both read it: the
/// two members are read leniently, and a level that is not text is skipped.
#[derive(Deserialize)]
pub(crate) struct ClaudeModelEffort {
    #[serde(rename = "supportsEffort", default, deserialize_with = "read_member")]
    supports_effort: Option<LenientElement<bool>>,
    #[serde(
        rename = "supportedEffortLevels",
        default,
        deserialize_with = "read_member"
    )]
    supported_effort_levels: Option<LenientElement<EffortList>>,
}

type EffortList = LenientList<LenientElement<String>>;

#[derive(Deserialize)]
struct CommandRow {
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
    #[serde(rename = "argumentHint", default, deserialize_with = "read_lenient")]
    argument_hint: Option<String>,
    #[serde(default, deserialize_with = "read_member")]
    aliases: Option<LenientElement<LenientList<LenientElement<String>>>>,
    #[serde(default, deserialize_with = "read_member")]
    builtin: Option<LenientElement<bool>>,
}

#[derive(Deserialize)]
struct AgentRow {
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
}

/// A partial list can establish known commands, but never the absence of an alias.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeCommandRows {
    /// The usable names, including names whose ownership is unknown.
    pub(crate) entries: Vec<ClaudeListedCommand>,
    /// Every command and alias could be identified, including on an empty list.
    pub(crate) complete: bool,
}

/// A name with its metadata where the process supplied a rich row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeListedCommand {
    /// The name, without its `/`.
    pub(crate) name: String,
    /// Absent for a bare name or an unreadable ownership marker.
    pub(crate) details: Option<ClaudeCommandDetails>,
}

impl ClaudeListedCommand {
    /// Whether Claude marks the command's own name as built in.
    pub(crate) fn builtin(&self) -> bool {
        self.details
            .as_ref()
            .is_some_and(|row| row.builtin == Some(true))
    }
}

/// Claude's declaration of a command, including ownership of its exact name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeCommandDetails {
    /// What it does.
    pub(crate) description: Option<String>,
    /// What follows the name.
    pub(crate) argument_hint: Option<String>,
    /// Other spellings, subordinate to an exact name.
    pub(crate) aliases: Option<Vec<String>>,
    /// Claude marks only its own commands.
    pub(crate) builtin: Option<bool>,
}

lenient_object!(RawModelRow, CommandRow, AgentRow);

/// What `reply` declares about the process's models, styles, fast mode, commands and agents.
pub(crate) fn read_claude_initialize_declaration(
    reply: Option<&RawValue>,
) -> ClaudeInitializeDeclaration {
    let reply = read_reply(reply);
    let mut models = Vec::new();
    let mut auto_mode_models = HashSet::new();
    for row in reply.models.map_or_default(|models| models.0) {
        let value = row.value.into_string();
        let resolved_model = row.resolved_model.map(CatalogText::into_string);
        if row.supports_auto_mode {
            auto_mode_models.insert(value.clone());
            auto_mode_models.extend(resolved_model.clone());
        }
        models.push(ClaudeOfferedModel {
            value,
            resolved_model,
            display_name: row.display_name.map(CatalogText::into_string),
            supports_fast_mode: row.supports_fast_mode,
            effort_levels: row.effort.into_levels(Some).0,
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
        commands: reply.commands,
        agents: read_listed_agents(reply.agents),
    }
}
impl ClaudeModelEffort {
    /// Readable levels and whether the list was incomplete. A partial list can
    /// still populate the picker but cannot rule out a previously chosen level.
    pub(crate) fn into_levels<T>(
        self,
        read: impl Fn(String) -> Option<T>,
    ) -> (Option<Vec<T>>, bool) {
        if matches!(self.supports_effort, Some(LenientElement(Some(false)))) {
            return (None, false);
        }
        let entries = match self.supported_effort_levels {
            Some(LenientElement(Some(levels))) => levels.0,
            Some(LenientElement(None)) => return (None, true),
            None => return (None, self.supports_effort.is_some()),
        };
        let count = entries.len();
        let levels: Vec<_> = entries
            .into_iter()
            .filter_map(|entry| entry.0.filter(|level| !level.is_empty()).and_then(&read))
            .collect();
        let incomplete =
            matches!(self.supports_effort, Some(LenientElement(None))) || levels.len() != count;
        ((!levels.is_empty()).then_some(levels), incomplete)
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
pub(crate) fn read_reloaded_commands(reply: Option<&RawValue>) -> Option<ClaudeCommandRows> {
    read_reply(reply).commands
}

// Keep an absent member distinct from a malformed one, including an explicit null.
fn read_member<'de, D: Deserializer<'de>, T: Lenient>(
    deserializer: D,
) -> Result<Option<LenientElement<T>>, D::Error> {
    LenientElement::deserialize(deserializer).map(Some)
}

/// The same rich rows arrive on initialize, plugin reload and a commands-changed push.
/// An older CLI can list a name twice. The builtin wins, at the original position.
/// Ignore malformed rows without mistaking an unreadable list for a valid empty list.
pub(crate) fn read_command_rows<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ClaudeCommandRows>, D::Error> {
    let Some(LenientList(rows)) =
        read_lenient::<_, LenientList<LenientElement<CommandRow>>>(deserializer)?
    else {
        return Ok(Some(ClaudeCommandRows::default()));
    };
    let mut complete = true;
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    for LenientElement(row) in rows {
        let Some(row) = row else {
            complete = false;
            continue;
        };
        let Some(name) = filter_non_empty(row.name) else {
            complete = false;
            continue;
        };
        let aliases = row.aliases.and_then(|member| {
            let Some(values) = member.0 else {
                complete = false;
                return None;
            };
            let mut aliases = Vec::new();
            for value in values.0 {
                if let Some(alias) = filter_non_empty(value.0) {
                    aliases.push(alias);
                } else {
                    complete = false;
                }
            }
            Some(aliases)
        });
        // A malformed marker cannot authorize a reset alias as a custom command.
        let known = !matches!(row.builtin, Some(LenientElement(None)));
        let builtin = row.builtin.and_then(|marker| marker.0);
        let declared = known
            && (builtin.is_some()
                || aliases.is_some()
                || row.description.is_some()
                || row.argument_hint.is_some());
        complete &= declared;
        let command = ClaudeListedCommand {
            name: name.clone(),
            details: declared.then(|| ClaudeCommandDetails {
                description: filter_non_empty(row.description),
                argument_hint: filter_non_empty(row.argument_hint),
                aliases,
                builtin,
            }),
        };
        match positions.entry(name) {
            std::collections::hash_map::Entry::Vacant(place) => {
                place.insert(entries.len());
                entries.push(command);
            }
            std::collections::hash_map::Entry::Occupied(place) => {
                // Duplicate names need not declare the same aliases.
                complete = false;
                if builtin == Some(true) {
                    entries[*place.get()] = command;
                }
            }
        }
    }
    Ok(Some(ClaudeCommandRows { entries, complete }))
}
