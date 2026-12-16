//! The session's next lead run for the items a lead run leaves waiting, its continue's reviews and
//! plan messages or an ended run's leftovers: queued for them, or, where a lead run opened since,
//! such as a turn its provider started, that run takes them. A lead run that ends between the reads
//! leaves the write or the retarget to try once more, so the items never stay on a run that ended.

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::queue_store::QueueItemRecord;
use sidekicks_session::run::agent::read_lead_agent_through;
use sidekicks_std::keyed_lock::KeyHold;

use super::QueueAdmission;
use crate::error::QueueError;
use crate::recorder::{RetargetRun, session_agent_queued};

/// Where the items a lead run left waiting went.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NextLeadRun {
    /// A next run queued for them, which the caller starts.
    Queued(RunId),
    /// A lead run that opened since, which took them and was handed what waits for it.
    Live(RunId),
}

impl QueueAdmission {
    /// Queues the session's next lead run for the waiting `items` on `provider_account_id`'s
    /// account, the one the run they waited for ran on, pointing each at it; a lead run opened
    /// since takes them instead and is handed what waits for it. Called under `hold`; fails as a
    /// read or a write fails, or as the second write is refused.
    pub(crate) async fn queue_next_lead_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        items: &[QueueItemRecord],
        provider_account_id: ProviderAccountId,
    ) -> Result<NextLeadRun, QueueError> {
        let session_id = *hold.key();
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let agent_id = read_lead_agent_through::<QueueError>(&self.deps.pool, session_id).await?;
        let run_config = self.lead_run_config(session_id).await?;
        let queued = session_agent_queued(
            session_id,
            run_id,
            agent_id,
            None,
            provider_account_id,
            run_config,
        );
        let now = WireInstant::now();
        let recorder = &self.deps.recorder;
        let mut is_tried_again = false;
        loop {
            let refused = match recorder.record_next_run(queued.clone(), items, &now).await {
                Ok(()) => return Ok(NextLeadRun::Queued(run_id)),
                Err(refused) if refused.is_refused() => refused,
                Err(error) => return Err(error.into()),
            };
            // A lead run opened since the read refused the write and takes the items; one that
            // ended between the reads leaves the write or the retarget to try once more.
            if let Some(live_run_id) = self.read_live_lead_run(session_id).await? {
                match recorder
                    .record_retarget(RetargetRun::Live(live_run_id), items, &now)
                    .await
                {
                    Ok(()) => {
                        self.deps.delivery.hand_waiting(hold, live_run_id).await?;
                        return Ok(NextLeadRun::Live(live_run_id));
                    }
                    Err(retarget) if retarget.is_refused() && !is_tried_again => {}
                    Err(error) => return Err(error.into()),
                }
            } else if is_tried_again {
                return Err(refused.into());
            }
            is_tried_again = true;
        }
    }
}
