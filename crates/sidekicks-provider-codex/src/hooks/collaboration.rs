//! Codex flattens native tool namespaces for hooks. Keep the original spelling for all
//! other hook consumers and resolve collaboration names against this launch only.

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

const V1: [&str; 3] = [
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
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct CollaborationTools(Vec<String>);

fn namespace(config: &Value) -> Option<&str> {
    config["features"]["multi_agent_v2"]["tool_namespace"].as_str()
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
        Self::new(
            std::iter::once(&read.config)
                .chain(project)
                .filter_map(namespace),
        )
    }

    /// A copy forces project trust off even when the parent read a trusted project.
    /// Walk the remaining layers highest first. A boolean replaces the whole table.
    pub(crate) fn without_project(read: &CodexConfigRead<Value>) -> Self {
        if read
            .origins
            .get("features.multi_agent_v2.tool_namespace")
            .is_some_and(|origin| origin.name.kind != CodexConfigLayerSource::PROJECT_KIND)
        {
            return Self::new(namespace(&read.config).into_iter());
        }
        for layer in read.layers.iter().flatten() {
            if layer.name.kind == CodexConfigLayerSource::PROJECT_KIND
                || layer.disabled_reason.is_some()
            {
                continue;
            }
            if let Some(prefix) = namespace(&layer.config) {
                return Self::new(std::iter::once(prefix));
            }
            if layer.config["features"]["multi_agent_v2"].is_boolean() {
                break;
            }
        }
        Self::default()
    }

    fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let mut custom = names
            .filter(|prefix| !matches!(*prefix, "" | "functions" | DEFAULT_NAMESPACE))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        custom.sort_unstable();
        custom.dedup();
        Self(custom)
    }

    fn tools(&self) -> impl Iterator<Item = (&str, &'static str)> {
        // V1's spawn is bare even when the shared runtime uses the V1 namespace.
        let shared = ["", DEFAULT_NAMESPACE]
            .into_iter()
            .chain(self.0.iter().map(String::as_str))
            .flat_map(|prefix| {
                SHARED.into_iter().filter_map(move |tool| {
                    (prefix != "multi_agent_v1" || tool != CODEX_SPAWN_TOOL)
                        .then_some((prefix, tool))
                })
            });
        shared.chain(V1.into_iter().map(|tool| ("", tool)))
    }

    /// Resolve only an exact spelling from this launch.
    pub(crate) fn name(&self, raw: &str) -> Option<&'static str> {
        self.tools()
            .find_map(|(prefix, tool)| (raw.strip_prefix(prefix) == Some(tool)).then_some(tool))
    }

    /// Escape custom namespaces as literal code points in Codex's Rust regex syntax.
    pub(crate) fn copy_matcher(&self) -> String {
        let names = self
            .tools()
            .map(|(prefix, tool)| {
                let name = format!("{prefix}{tool}");
                if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    name
                } else {
                    name.chars().flat_map(char::escape_unicode).collect()
                }
            })
            .collect::<Vec<_>>();
        format!("^({})$", names.join("|"))
    }
}
