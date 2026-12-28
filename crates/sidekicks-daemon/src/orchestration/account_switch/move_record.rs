//! The record of each session a driver moved onto another account with no switch waiting on the
//! move, as one attached to a service that changes account outside a switch: it lands as a
//! switch's lead lands.

use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::provider_binding::mint_switch_id;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::account::{
    SessionAccountMove, SessionAccountMoveOutcome,
};
use sidekicks_provider::port::session_account_move::SessionAccountMoveRecorder;
use sidekicks_session::run::agent::followers::read_move_binding;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::task::JoinHandle;

use super::{AccountSwitch, ConversationReadError, Landing, skip_unreadable};

/// The record of each session a driver moved onto another account with no switch waiting on the
/// move: it lands as a switch's lead lands, through the switch's own landing. It holds the switch
/// weakly, since the switch holds the level control whose drivers hold this record, so a strong
/// hold would keep them all alive for good.
pub(crate) struct SessionAccountMoveRecord {
    switch: Weak<AccountSwitch>,
    machine_device_id: DeviceId,
}

impl SessionAccountMoveRecord {
    /// The record landing each move through `switch` while it lives, by `machine_device_id` where
    /// no person's switch moved the session.
    pub(crate) fn new(switch: &Arc<AccountSwitch>, machine_device_id: DeviceId) -> Self {
        Self {
            switch: Arc::downgrade(switch),
            machine_device_id,
        }
    }

    /// Reads the agent that received `moved`, then records the move by `actor` or this machine's
    /// own device and returns the task watching its first request; `None`
    /// for a move a newer one replaced, which that one records, and, logged, where the switch is
    /// gone, as while the daemon stops, the agent cannot be read or the log names no agent.
    pub(crate) async fn land(
        &self,
        moved: SessionAccountMove,
        actor: Option<DeviceId>,
    ) -> Option<JoinHandle<()>> {
        let target = moved.target;
        let session_id = target.session_id;
        let SessionAccountMoveOutcome::Landed {
            provider_account_id: to,
            previous_provider_account_id,
            first_request,
        } = moved.outcome
        else {
            return None;
        };
        let Some(switch) = self.switch.upgrade() else {
            tracing::warn!(
                %session_id,
                "the switch is gone, so a session moved onto another account goes unrecorded"
            );
            return None;
        };
        // Capture the agent that received the report. The guarded append checks its identity
        // again and uses the binding and payer current at the write.
        let damaged_from = Arc::clone(&switch.deps.read_damaged_from_sequence);
        let read = switch
            .deps
            .reads
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, ConversationReadError> {
                    let read_bound = session_read_bound(&*damaged_from, &session_id, None);
                    let snapshot = reader.unchecked_transaction()?;
                    let Some(current) = read_move_binding(&snapshot, target, read_bound)? else {
                        return Ok(None);
                    };
                    Ok(Some(Landing {
                        switch_id: mint_switch_id(),
                        target,
                        lead: current.lead,
                    }))
                },
            )
            .await;
        let mut lead = match read {
            Ok(Some(lead)) => lead,
            Ok(None) => {
                tracing::warn!(
                    %session_id,
                    "an account move names no readable agent, so nothing records it"
                );
                return None;
            }
            Err(error) => {
                skip_unreadable(session_id, &error);
                return None;
            }
        };
        let actor = actor.unwrap_or_else(|| self.machine_device_id.clone());
        switch
            .land(&mut lead, previous_provider_account_id, &to, &actor)
            .await;
        let watch = switch.watch_first_request(lead, to, actor, first_request);
        Some(tokio::spawn(async move {
            if target.independent_agent.is_none() {
                switch.reconcile_reviewed(session_id).await;
            }
            super::finish_landings(vec![watch]).await;
        }))
    }
}

impl SessionAccountMoveRecorder for SessionAccountMoveRecord {
    /// Lands the move as [`SessionAccountMoveRecord::land`] does, its task left to run.
    fn record_account_moved(
        &self,
        moved: SessionAccountMove,
        actor: Option<DeviceId>,
    ) -> BoxFuture<'_, ()> {
        async move {
            drop(self.land(moved, actor).await);
        }
        .boxed()
    }
}
