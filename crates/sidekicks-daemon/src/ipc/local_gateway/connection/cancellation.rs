//! Request ids may repeat. Keep each invocation cancelable until its own reply settles.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_ipc::jsonrpc_error_mapping::CallFailure;
use sidekicks_ipc::registry::DispatchError;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{MessageEncodeError, encode_error_reply};

/// Every request still waiting for a result or a required write receipt.
#[derive(Default)]
pub(super) struct CancelTable {
    calls: Mutex<HashMap<JsonRpcId, Vec<(u64, CancellationToken)>>>,
}

/// One invocation, independently removed even when another call uses the same id.
pub(super) struct CallRegistration {
    table: Arc<CancelTable>,
    id: JsonRpcId,
    call: u64,
    cancellation: CancellationToken,
}

/// A receipt follows its result to the final frame. Dropping it reports an unwritten result.
pub(in crate::ipc::local_gateway) struct WriteReceipt {
    registration: CallRegistration,
    sender: oneshot::Sender<()>,
    /// A previous DATA frame reached the peer, so replacing the result requires an ABORT.
    pub(in crate::ipc::local_gateway) has_prefix: bool,
}

impl CancelTable {
    /// Register this invocation until its owner drops it.
    pub(super) fn insert(
        self: &Arc<Self>,
        id: JsonRpcId,
        call: u64,
        cancellation: CancellationToken,
    ) -> CallRegistration {
        lock(&self.calls)
            .entry(id.clone())
            .or_default()
            .push((call, cancellation.clone()));
        CallRegistration {
            table: Arc::clone(self),
            id,
            call,
            cancellation,
        }
    }

    /// Cancel all live invocations of this request id.
    pub(super) fn cancel(&self, id: &JsonRpcId) {
        if let Some(entries) = lock(&self.calls).get(id) {
            for (_call, cancellation) in entries {
                cancellation.cancel();
            }
        }
    }
}

impl CallRegistration {
    /// Keep cancellation active through the final frame.
    pub(super) fn until_written(self, sender: oneshot::Sender<()>) -> WriteReceipt {
        WriteReceipt {
            registration: self,
            sender,
            has_prefix: false,
        }
    }
}

impl Drop for CallRegistration {
    fn drop(&mut self) {
        let mut calls = lock(&self.table.calls);
        if let Some(entries) = calls.get_mut(&self.id) {
            entries.retain(|(number, _token)| *number != self.call);
            if entries.is_empty() {
                calls.remove(&self.id);
            }
        }
    }
}

impl WriteReceipt {
    /// Preserve the invocation's own id when replacing an unwritten result on lane 0.
    pub(in crate::ipc::local_gateway) fn canceled_reply(
        &self,
    ) -> Result<Bytes, MessageEncodeError> {
        encode_error_reply(
            CallFailure::Dispatch(DispatchError::Canceled),
            self.registration.id.clone(),
        )
    }

    /// The handler withdrew the result or the client canceled the call.
    pub(in crate::ipc::local_gateway) fn is_withdrawn(&self) -> bool {
        self.sender.is_closed() || self.registration.cancellation.is_cancelled()
    }

    /// Stop a pending write if its handler or caller gives up while the stream is blocked.
    pub(in crate::ipc::local_gateway) async fn withdrawn(&mut self) {
        tokio::select! {
            () = self.sender.closed() => {}
            () = self.registration.cancellation.cancelled() => {}
        }
    }

    /// A canceled caller cannot take ownership even if its queued reply drained on close.
    pub(in crate::ipc::local_gateway) fn confirm(self) {
        if !self.registration.cancellation.is_cancelled() && self.sender.send(()).is_err() {
            tracing::debug!("a reply was written after its handler stopped waiting");
        }
    }
}
