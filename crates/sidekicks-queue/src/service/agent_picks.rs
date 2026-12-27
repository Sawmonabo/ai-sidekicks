//! Keep a saved target attached only to the submission for which the person chose it.

use std::collections::{HashMap, HashSet};

use sidekicks_agent::definition::run_start_resolution::AgentResolutionError;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::AgentQueueItemCreateRequest;

use super::RunQueue;
use super::receipts::MessageSource;
use crate::error::QueueError;

impl RunQueue {
    /// Check the picker revision and its visible text against this caller's pack.
    /// Invocation still checks the actual run, target, restrictions and remaining grant.
    pub(super) async fn check_agent_picks(
        &self,
        request: &AgentQueueItemCreateRequest,
        caller: &ProviderId,
        source: MessageSource,
    ) -> Result<(), QueueError> {
        if request.agents.is_empty() {
            return Ok(());
        }
        let changed = || AgentResolutionError::TargetChanged.into_refusal();
        if !matches!(source, MessageSource::Person)
            || request.retry_turn.is_some()
            || request.to.is_some()
        {
            return Err(changed().into());
        }
        let prefix = self.providers.descriptor(caller)?.agent_call_prefix;
        let pack = self
            .providers
            .session_packs
            .require_port()?
            .agents(request.session_id, caller.clone())
            .await?;
        let mut targets = pack
            .iter()
            .map(|agent| (agent.name.as_str(), agent))
            .collect::<HashMap<_, _>>();
        let mut expected = HashSet::new();
        for pick in &request.agents {
            let id = pick.form.identifier.as_str();
            let text = pick.form.text.as_str();
            if pick.caller_provider != *caller
                || text.strip_prefix(prefix) != Some(id)
                || !targets
                    .remove(id)
                    .is_some_and(|target| target.matches_pick(pick))
            {
                return Err(changed().into());
            }
            expected.insert(text);
        }
        for word in request.content.as_str().split_whitespace() {
            expected.remove(word);
            if expected.is_empty() {
                return Ok(());
            }
        }
        Err(changed().into())
    }
}
