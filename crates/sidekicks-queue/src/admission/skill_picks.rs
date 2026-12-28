//! Resolves the skills a send picked as the session's provider loads them, behind the memory gate
//! when the read would start the provider's process.

use sidekicks_contracts::run::queue::{AgentQueueItemCreateRequest, MessageText};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::{ProviderDriver, SessionLaunch};
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::QueueAdmission;
use super::gate::provider_timed_out;
use super::start::WorkTarget;
use crate::error::QueueError;
use crate::refusals::skill_not_listed;

/// A message checked against the provider's catalog before queue admission.
pub(crate) struct ResolvedSkills {
    /// Rechecked on acquiring the queue so a change can discard this result.
    pub(crate) target: WorkTarget,
    /// The original text with the selected skills applied once.
    pub(crate) content: MessageText,
}

impl QueueAdmission {
    /// Resolve requested skills against the provider's catalog only for sends that pick them. A
    /// start of the session's queued run is waited for first, so the read never takes a second
    /// place behind it, and a read that would start the provider's process waits at the gate
    /// itself and leaves it once the read settles. Refuses `provider.timeout` when either wait
    /// outlives the delivery timeout, `skill.pathRefused` for a pick the provider does not list,
    /// and as the driver refuses a pick. Recheck the account after either wait and discard
    /// a catalog result if the session moved during the read.
    pub(crate) async fn resolve_skill_picks(
        &self,
        expected: &WorkTarget,
        driver: &dyn ProviderDriver,
        request: &AgentQueueItemCreateRequest,
    ) -> Result<Option<ResolvedSkills>, QueueError> {
        let Some(picks) = request.skills.as_deref().filter(|picks| !picks.is_empty()) else {
            return Ok(None);
        };
        let source = self
            .deps
            .providers
            .session_packs
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let session_id = expected.launch.session_id;
        let provider = &expected.provider;
        let live_run_id = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).read_live_lead_run(&session_id)?)
            })
            .await?;
        if let Some(live_run_id) = live_run_id
            && self.reached_limit(session_id).await?.is_none()
        {
            let start = self.lock().starts.get(&live_run_id).cloned();
            if let Some(mut start) = start {
                let waited = tokio::time::timeout(
                    self.deps.delivery_timeout,
                    start.wait_for(|is_done| *is_done),
                )
                .await;
                if waited.is_err() {
                    return Err(provider_timed_out(session_id).into());
                }
            }
        }
        let sessions = &self.deps.provider_sessions;
        loop {
            let current = self.work_target(session_id).await?;
            expected.require_destination(&current)?;
            if current.awaiting_payer(sessions) {
                sessions
                    .wait_for_landing(session_id.into(), provider)
                    .await?;
                continue;
            }
            let provider_account_id = current.launch.provider_account_id.clone();
            let place = if driver.skill_resolve_starts_process()
                && driver
                    // A cold command listing reads the account home independently
                    // of the service that will eventually own the turn.
                    .starts_process(SessionLaunch {
                        is_fresh: false,
                        session_id,
                        provider_account_id: provider_account_id.clone(),
                        account_pin: SessionAccountPin::Pinned,
                        runtime_metadata: None,
                    })
                    .await
            {
                Some(self.wait_for_start(session_id, provider).await?)
            } else {
                None
            };
            let held = sessions
                .hold_start_account_free(session_id, provider.clone(), provider_account_id.clone())
                .await?;
            if current.awaiting_payer(sessions) {
                continue;
            }
            let current = self.work_target(session_id).await?;
            expected.require_destination(&current)?;
            if !held.covers(provider, &current.launch.provider_account_id) {
                continue;
            }
            let mut content = request.content.clone();
            let resolved = async {
                let pack = source.skills(session_id, provider.clone()).await?;
                sidekicks_agent::skill::picks::apply_picks(&pack, picks, &mut content)
                    .map_err(skill_not_listed)?;
                driver
                    .resolve_skill_picks(session_id, provider_account_id, picks.to_vec())
                    .await?;
                Ok::<_, QueueError>(())
            }
            .await;
            drop(place);
            let current = self.work_target(session_id).await?;
            expected.require_destination(&current)?;
            if held.covers(provider, &current.launch.provider_account_id) {
                resolved?;
                return Ok(Some(ResolvedSkills {
                    target: current,
                    content,
                }));
            }
        }
    }
}
