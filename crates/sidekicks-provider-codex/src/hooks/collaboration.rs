//! Codex flattens native tool namespaces for hooks. Keep the original spelling for all
//! other hook consumers and resolve collaboration names against this launch only.

use std::sync::{Arc, LazyLock};

use serde_json::Value;

use crate::config_read::{CodexConfigLayerSource, CodexConfigRead};

/// V1's spawn has no prefix at the hook. V2 and V3 normally include their namespace.
pub(crate) const CODEX_SPAWN_TOOL: &str = "spawn_agent";
/// V1's namespaced follow-up.
pub(crate) const CODEX_SEND_INPUT_TOOL: &str = "multi_agent_v1send_input";
/// The only call naming its recipient by id instead of target.
pub(crate) const CODEX_RESUME_AGENT_TOOL: &str = "multi_agent_v1resume_agent";
/// Send a message on the shared runtime.
pub(crate) const CODEX_SEND_MESSAGE_TOOL: &str = "send_message";
/// Wake an idle worker.
pub(crate) const CODEX_FOLLOWUP_TASK_TOOL: &str = "followup_task";
/// Interrupt a worker's current turn.
pub(crate) const CODEX_INTERRUPT_AGENT_TOOL: &str = "interrupt_agent";

const V1: [&str; 4] = [
    CODEX_SPAWN_TOOL,
    CODEX_SEND_INPUT_TOOL,
    CODEX_RESUME_AGENT_TOOL,
    "multi_agent_v1close_agent",
];
const SHARED: [&str; 5] = [
    CODEX_SPAWN_TOOL,
    CODEX_SEND_MESSAGE_TOOL,
    CODEX_FOLLOWUP_TASK_TOOL,
    CODEX_INTERRUPT_AGENT_TOOL,
    "stop_agent",
];
const DEFAULT_NAMESPACE: &str = "collaboration";

/// Only namespaces selected by Codex or a project layer enabled at launch.
#[derive(Clone, Debug)]
pub(crate) struct CollaborationTools(Arc<[(String, &'static str)]>);

impl Default for CollaborationTools {
    fn default() -> Self {
        static DEFAULT: LazyLock<CollaborationTools> =
            LazyLock::new(|| CollaborationTools::new(std::iter::empty()));
        DEFAULT.clone()
    }
}

impl CollaborationTools {
    /// A folder read can precede admission of its project settings.
    pub(crate) fn read(read: &CodexConfigRead<Value>) -> Self {
        let project = read
            .layers
            .iter()
            .flatten()
            .filter(|layer| {
                layer.name.kind == CodexConfigLayerSource::PROJECT_KIND
                    && layer.disabled_reason.is_some()
            })
            .map(|layer| &layer.config);
        let names = std::iter::once(&read.config)
            .chain(project)
            .filter_map(|config| config["features"]["multi_agent_v2"]["tool_namespace"].as_str());
        let mut names = names.peekable();
        if names.peek().is_none() {
            Self::default()
        } else {
            Self::new(names)
        }
    }

    fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let mut tools: Vec<_> = V1.into_iter().map(|name| (name.to_owned(), name)).collect();
        // Codex treats the empty and functions namespaces as bare. V1's spawn is
        // special even when the shared runtime uses the V1 namespace.
        for prefix in ["", DEFAULT_NAMESPACE].into_iter().chain(names) {
            if prefix == "functions" {
                continue;
            }
            for tool in SHARED {
                if prefix == "multi_agent_v1" && tool == CODEX_SPAWN_TOOL {
                    continue;
                }
                let name = format!("{prefix}{tool}");
                if !tools.iter().any(|(raw, _)| raw == &name) {
                    tools.push((name, tool));
                }
            }
        }
        Self(tools.into())
    }

    /// Resolve only an exact spelling from this launch.
    pub(crate) fn name(&self, raw: &str) -> Option<&'static str> {
        self.0
            .iter()
            .find(|(name, _)| name == raw)
            .map(|(_, tool)| *tool)
    }

    /// Escape custom namespaces as literal code points in Codex's Rust regex syntax.
    pub(crate) fn copy_matcher(&self) -> String {
        let names = self
            .0
            .iter()
            .map(|(name, _)| {
                if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    name.clone()
                } else {
                    name.chars().flat_map(char::escape_unicode).collect()
                }
            })
            .collect::<Vec<_>>();
        format!("^({})$", names.join("|"))
    }
}
