//! Conversation instructions and the client context delivered with a lead's input.

use super::{CodexInputContext, CodexThreadSettings};
use crate::app_server_protocol::{AdditionalContextEntry, AdditionalContextKind};
use crate::mcp::session_table::CodexLoadedServers;
use crate::session::state::CodexSessionRecord;
use crate::tools::CodexToolAccess;

impl CodexSessionRecord {
    /// A resumed thread can keep its earlier developer instructions. Send the complete
    /// client context with the input so Codex can compare each stable key with its history.
    pub(crate) fn input_context(&self, thread_id: &str) -> Option<CodexInputContext> {
        if thread_id != self.thread_id || self.thread_settings.agent.is_some() {
            return None;
        }
        let transcript = self.thread_settings.planning_transcript.as_ref()?;
        let entry = AdditionalContextEntry {
            kind: AdditionalContextKind::Application,
            value: transcript.context().to_owned(),
            name: None,
        };
        Some(CodexInputContext::from([(
            "planning_transcript".to_owned(),
            entry,
        )]))
    }
}

impl CodexThreadSettings {
    /// A copy has no session callbacks. Only its existing grants can require an override.
    pub(crate) fn has_copy_instructions(&self) -> bool {
        self.project_notes().is_some() || self.agent_instructions().is_some()
    }

    /// A developer override replaces Codex's configured text. Rebuild it from this
    /// attempt's effective config and grants, never from a previous thread override.
    pub(crate) fn developer_instructions(&self, loaded: &CodexLoadedServers) -> Option<String> {
        let agent = self.agent_instructions();
        let notes = self.note_instructions();
        let additions = [
            agent.as_deref(),
            notes.as_deref(),
            loaded.session_instructions,
        ];
        if additions.iter().all(Option::is_none) {
            return None;
        }
        let sections = loaded
            .developer_instructions
            .as_deref()
            .into_iter()
            .chain(additions.into_iter().flatten())
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>();
        Some(sections.join("\n\n"))
    }

    // Codex keeps the patch tool's schema even when its calls are refused by the pre-tool hook.
    fn agent_instructions(&self) -> Option<String> {
        let agent = self.agent_settings.as_ref()?;
        let mut instructions = agent.instructions().into_owned();
        if let Some(access) = CodexToolAccess::for_agent(agent) {
            access.add_to_instructions(&mut instructions);
        }
        (!instructions.is_empty()).then_some(instructions)
    }
}
