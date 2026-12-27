//! Direct and native starts share the queue's per-session hold. Pending native calls
//! and interrupted runs being reopened count until the tree records their starts.

use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::run_control::{
    HelperAdmission, HelperOpening, HelperReservation, NativeHelperStart,
};
use sidekicks_session::agent_tree::read::delegation::{Capacity, ChildStart, child_capacity};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::QueueAdmission;
use crate::error::QueueError;

pub(super) type NativeStarts = Arc<Mutex<Vec<NativeHelperStart>>>;

#[derive(Debug)]
struct Opening {
    starts: NativeStarts,
    call: NativeHelperStart,
}

impl HelperOpening for Opening {}

impl Drop for Opening {
    fn drop(&mut self) {
        lock(&self.starts).retain(|other| other != &self.call);
    }
}

/// The approval driver runs inside the queue's serialized press. A native
/// tool call or a discussion asks for a place from outside the hold.
pub(super) enum NativeRequest {
    Call,
    Approval,
}

impl HelperAdmission for QueueAdmission {
    fn reserve_helper(&self, start: NativeHelperStart) -> BoxFuture<'_, HelperReservation> {
        self.reserve_native(start, NativeRequest::Call)
    }
}

impl QueueAdmission {
    pub(super) fn reserve_native(
        &self,
        start: NativeHelperStart,
        request: NativeRequest,
    ) -> BoxFuture<'_, HelperReservation> {
        Box::pin(async move {
            match self.reserve_native_start(start, request).await {
                Ok(place) => Ok(place),
                Err(QueueError::Refused(reason)) => Err(reason),
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "reading the helper limit failed"
                    );
                    Err(DomainError::new(
                        "Couldn’t check this session’s Sidekick limit.",
                        RefusalCode::ProviderUnavailable,
                    ))
                }
            }
        })
    }

    async fn reserve_native_start(
        &self,
        start: NativeHelperStart,
        request: NativeRequest,
    ) -> Result<Option<Box<dyn HelperOpening>>, QueueError> {
        let session_id = start.session_id;
        let _hold = match request {
            NativeRequest::Call => Some(self.deps.session_lock.hold_checked(session_id).await?),
            NativeRequest::Approval => {
                if self.reached_limit(session_id).await?.is_some() {
                    return Err(DomainError::new(
                        "This session has reached its spending limit.",
                        RefusalCode::DaemonLimitExceeded,
                    )
                    .into());
                }
                None
            }
        };
        if !self
            .needs_place(session_id, ChildStart::Native(start.clone()))
            .await?
        {
            return Ok(None);
        }
        let mut pending = lock(&self.native_starts);
        if pending.contains(&start) {
            return Err(DomainError::new(
                "This Sidekick is already starting.",
                RefusalCode::DaemonLimitExceeded,
            )
            .into());
        }
        pending.push(start.clone());
        Ok(Some(Box::new(Opening {
            starts: Arc::clone(&self.native_starts),
            call: start,
        })))
    }

    /// A direct dispatch keeps the hold through its queued receipt.
    pub(crate) async fn check_child_start(
        &self,
        hold: &KeyHold<'_, SessionId>,
        parent: RunId,
        target: Option<AgentId>,
    ) -> Result<(), QueueError> {
        self.needs_place(*hold.key(), ChildStart::Direct { parent, target })
            .await?;
        Ok(())
    }

    /// Check a child's original ancestry before accepting or restarting its next opening.
    pub(crate) async fn check_child_restart(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        self.needs_place(*hold.key(), ChildStart::Restart(run_id))
            .await?;
        Ok(())
    }

    async fn needs_place(
        &self,
        session_id: SessionId,
        start: ChildStart,
    ) -> Result<bool, QueueError> {
        let Some(limits) = self.deps.engine.delegation_limits() else {
            return Ok(false);
        };
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        let pending = lock(&self.native_starts)
            .iter()
            .filter(|call| call.session_id == session_id)
            .cloned()
            .collect::<Vec<_>>();
        let starting: HashSet<RunId> = self.lock().starts.keys().copied().collect();
        let capacity = self
            .deps
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, Box<dyn Error + Send + Sync>> {
                    let snapshot = reader.unchecked_transaction()?;
                    Ok(child_capacity(
                        &snapshot, session_id, bound, &limits, &pending, &starting, start,
                    )?)
                },
            )
            .await
            .map_err(QueueError::AgentStart)?;
        match capacity {
            Capacity::Available => Ok(true),
            Capacity::Unmetered => Ok(false),
            Capacity::Full(reason) => {
                Err(DomainError::new(reason, RefusalCode::DaemonLimitExceeded).into())
            }
        }
    }
}
