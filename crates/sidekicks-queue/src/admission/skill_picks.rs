//! Resolves the skills a send picked as the session's provider loads them, behind the memory gate
//! when the read would start the provider's process.

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{MessageText, QueuedSkillPick};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::{ProviderDriver, SessionLaunch};
use sidekicks_provider::driver::run_control::PickedSkill;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::QueueAdmission;
use super::gate::provider_timed_out;
use crate::error::QueueError;
use crate::refusals::skill_not_listed;
use crate::send::run_changed;

impl QueueAdmission {
    /// The skills `picks` names as the session's provider loads them: none asked, none read. A
    /// start of the session's queued run is waited for first, so the read never takes a second
    /// place behind it, and a read that would start the provider's process waits at the gate
    /// itself and leaves it once the read settles. Refuses `provider.timeout` when either wait
    /// outlives the delivery timeout, `skill.pathRefused` for a pick the provider does not list,
    /// and as the driver refuses a pick. `provider_account_id` is the account the session's runs
    /// are admitted against.
    pub(crate) async fn resolve_skill_picks(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        provider_account_id: ProviderAccountId,
        driver: &dyn ProviderDriver,
        picks: Option<Vec<QueuedSkillPick>>,
        text: &mut MessageText,
    ) -> Result<Option<Vec<PickedSkill>>, QueueError> {
        let Some(picks) = picks.filter(|picks| !picks.is_empty()) else {
            return Ok(None);
        };
        let source = self
            .deps
            .providers
            .session_packs
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let pack = source.skills(session_id, provider.clone()).await?;
        sidekicks_agent::skill::picks::apply_picks(&pack, &picks, text)
            .map_err(skill_not_listed)?;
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
        let current = self.work_target(session_id).await?;
        if &current.provider != provider
            || current.launch.provider_account_id != provider_account_id
        {
            return Err(run_changed(session_id).into());
        }
        let resolved = driver
            .resolve_skill_picks(session_id, provider_account_id, picks)
            .await;
        drop(place);
        match resolved {
            Ok(skills) => Ok(Some(skills)),
            Err(DriverError::SkillNotListed(pick)) => Err(skill_not_listed(&pick).into()),
            Err(error) => Err(error.into()),
        }
    }
}
