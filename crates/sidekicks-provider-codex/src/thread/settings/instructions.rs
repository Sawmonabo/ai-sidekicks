//! Conversation instructions for one Codex start, fork or reactivation.

use sidekicks_provider::hand_over::PlanningTranscript;

use super::CodexThreadSettings;
use crate::mcp::session_table::CodexLoadedServers;
use crate::tools::CodexToolAccess;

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
            self.planning_transcript
                .as_ref()
                .map(PlanningTranscript::context),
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
