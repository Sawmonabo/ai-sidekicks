//! A standing rule a provider keeps on its asks, over the kind of action it covers, as the
//! approval store writes it.

use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;

/// A provider's original command pattern and the words it names before an argument wildcard.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CommandPattern {
    /// The exact text to hand back and store in provider settings.
    pub native: String,
    /// The literal prefix of a rule that also allows further arguments.
    pub prefix: Option<String>,
}

impl CommandPattern {
    /// The words the provider's choice covers.
    pub fn subject(&self) -> &str {
        self.prefix.as_deref().unwrap_or(&self.native)
    }
}

/// A standing rule the provider keeps: an allow made on an approval or a host's block made on a
/// network decline, for the session or in the project's own rule file. `subject` is the words the
/// card named, of the kind of action the ask was: a provider's command, a
/// file's path, a host, or a tool's name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ProviderAskRule {
    /// The rule's reach.
    pub kind: RememberedScopeKind,
    /// Whether it allows or blocks.
    pub sense: RememberedRuleSense,
    /// The kind of action it covers.
    pub action: ToolCallActionKind,
    /// The words the card named.
    pub subject: String,
    /// Native command patterns when the provider proposed pattern rules for both scopes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_patterns: Vec<CommandPattern>,
}

impl ProviderAskRule {
    /// Tests a single literal invocation against the actual words of the stored grant.
    /// Exact session decisions belong to the provider and cannot match here.
    pub fn matches_command(&self, words: &[String]) -> bool {
        if self.action != ToolCallActionKind::Command {
            return false;
        }
        let matches = |text: &str, is_prefix: bool| {
            shlex::split(text).is_some_and(|pattern| {
                !pattern.is_empty()
                    && (is_prefix || words.len() == pattern.len())
                    && words.starts_with(&pattern)
            })
        };
        if self.command_patterns.is_empty() {
            return self.kind == RememberedScopeKind::Project && matches(&self.subject, true);
        }
        self.command_patterns
            .iter()
            .any(|pattern| matches(pattern.subject(), pattern.prefix.is_some()))
    }
}
