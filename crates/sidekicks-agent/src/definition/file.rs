//! Agent files in their three forms, this product's own Markdown file, Claude Code's Markdown
//! agent file and Codex's TOML role file, each read into one record and written back. A read that
//! fails is that provider's load failure, never a dropped entry. A provider's own file is edited in
//! place, only the keys a change names and never a key its provider does not read; a plugin's file
//! has no writer.

use std::path::PathBuf;

use sidekicks_contracts::agent::definition::binding::{
    AgentListedBindings, AgentListedProviderBinding, INHERIT_MODEL, ProviderToken,
    SupportedListedBinding,
};
use sidekicks_contracts::agent::definition::{
    AGENT_REASON_MAX_LEN, AgentAccentHue, AgentHooks, AgentMemoryScope, ProviderLoadError, ToolName,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText, NulFreeText, TextError};
use sidekicks_provider::driver::native_helpers::NativeAgentOptions;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_std::yaml::FrontMatterEditError;

pub mod claude;
pub mod codex;
pub mod ours;

/// The mode a new agent file is made with, less the umask: the person's to read and write, every
/// other account's to read, as an editor makes a file.
pub(super) const NEW_AGENT_FILE_MODE: u32 = 0o644;

/// One agent file read into the record's shape: what its form holds, and `None` or empty for what
/// it has no place for, which the record beside the file supplies.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentFileRecord {
    /// Native launch behavior and access rules, without any inline credentials.
    pub native: Option<NativeAgentOptions>,
    /// The name.
    pub name: ToolName,
    /// The description.
    pub description: String,
    /// A glyph key; only this product's own file holds one.
    pub icon: Option<NonEmptyText>,
    /// The hue; only this product's own file holds one.
    pub accent_hue: Option<AgentAccentHue>,
    /// The default binding and its overrides. A native file can inherit the provider model.
    pub bindings: AgentListedBindings,
    /// The instructions: the Markdown body, or a role file's developer instructions.
    pub instructions: String,
    /// The goal; only this product's own file holds one.
    pub goal: Option<String>,
    /// The tools, `None` for the driver's defaults and empty for none.
    pub tool_allowlist: Option<Vec<ToolName>>,
    /// The turn cap; only this product's own file holds one.
    pub turn_cap: Option<SafeInt<1>>,
    /// The agent's own hooks.
    pub hooks: Option<AgentHooks>,
    /// Where its memory lives.
    pub memory_scope: Option<AgentMemoryScope>,
}

impl AgentFileRecord {
    /// A copied role keeps its native model and options only on its own provider.
    pub(super) fn native_for(&self, provider: &ProviderId) -> Option<&NativeAgentOptions> {
        self.native
            .as_ref()
            .filter(|options| &options.access.provider_name == provider)
    }

    // External documents pass through the same text rules as editor requests before
    // a scan can submit them to the shared SQLite transaction.
    fn checked_text(mut self) -> Result<Self, TextError> {
        self.description = NulFreeText::<{ usize::MAX }>::new(self.description)?.into_string();
        self.instructions = NulFreeText::<{ usize::MAX }>::new(self.instructions)?.into_string();
        self.goal = self
            .goal
            .map(NulFreeText::<{ usize::MAX }, true>::new)
            .transpose()?
            .map(NulFreeText::into_string);
        Ok(self)
    }
}

/// A provider file can name an effort while leaving its model to the provider.
pub(super) fn native_binding(
    provider: &ProviderId,
    model: Option<ProviderToken>,
    effort: Option<ProviderToken>,
) -> AgentListedBindings {
    AgentListedBindings {
        default: AgentListedProviderBinding::Supported(SupportedListedBinding {
            provider_name: provider.clone(),
            unsupported_provider_name: None,
            model_id: model.unwrap_or_else(|| {
                ProviderToken::new(INHERIT_MODEL.to_owned()).expect("inherit fits")
            }),
            provider_account_id: None,
            effort,
            larger_window: None,
        }),
        overrides: Vec::new(),
    }
}

/// The fields one edit changes: `None` leaves a field's key as the file has it, and an inner
/// `None` takes the key out.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentFileChange {
    /// The new name.
    pub name: Option<ToolName>,
    /// The new description.
    pub description: Option<String>,
    /// The new instructions.
    pub instructions: Option<String>,
    /// The new model.
    pub model: Option<Option<ProviderToken>>,
    /// The new effort.
    pub effort: Option<Option<ProviderToken>>,
    /// The new tools.
    pub tool_allowlist: Option<Option<Vec<ToolName>>>,
    /// The new hooks.
    pub hooks: Option<Option<AgentHooks>>,
    /// The new memory scope.
    pub memory_scope: Option<Option<AgentMemoryScope>>,
}

/// Why an agent file could not be written.
#[derive(Debug, thiserror::Error)]
pub(super) enum AgentFileWriteError {
    /// The Markdown file's front matter could not be edited.
    #[error("editing the front matter of {} failed", path.display())]
    FrontMatter {
        /// The file.
        path: PathBuf,
        /// The editor's failure.
        #[source]
        failure: FrontMatterEditError,
    },
    /// The role file is not TOML the editor can read.
    #[error("editing the role file {} failed", path.display())]
    RoleFile {
        /// The file.
        path: PathBuf,
        /// The TOML editor's failure.
        #[source]
        failure: toml_edit::TomlError,
    },
    /// The record could not be put in the file's form.
    #[error("writing the record of {} failed", path.display())]
    Record {
        /// The file.
        path: PathBuf,
        /// The serializer's failure.
        #[source]
        failure: serde_json::Error,
    },
}

/// `provider`'s load failure with `reason`, cut to the reason's cap; a blank reason reads as the
/// file not loading at all.
pub(crate) fn load_failure(provider: &ProviderId, reason: &str) -> ProviderLoadError {
    let cut = cut_to_code_points(reason, AGENT_REASON_MAX_LEN);
    let reason = FreeFormText::new(cut.to_owned())
        .or_else(|_| FreeFormText::new("The file does not load".to_owned()))
        .expect("a fixed reason is free-form text");
    ProviderLoadError {
        provider: provider.clone(),
        reason,
        source_unavailable: None,
    }
}

/// The tool list a change sets, as the JSON value a front matter key takes.
pub(crate) fn tool_list_value(tools: &[ToolName]) -> serde_json::Value {
    serde_json::Value::Array(
        tools
            .iter()
            .map(|tool| serde_json::Value::String(tool.as_str().to_owned()))
            .collect(),
    )
}
