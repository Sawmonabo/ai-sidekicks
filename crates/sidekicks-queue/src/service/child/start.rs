//! A direct dispatch never accepts device fields from a delegated tool call.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::orchestration::AgentRunCreateRequest;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::account::resolver::{
    current_registered_account, registered_provider_account,
};
use sidekicks_provider::driver::callback_tool::{BridgeChoice, BridgeOpening, BridgeScope};
use sidekicks_session::queue_store::{BridgeTask, QueueItemReader};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workspace::working_folder::read_working_folder;

use super::BridgeMessage;
use crate::admission::Dispatch;
use crate::error::QueueError;

/// The original caller and the task it is permitted to dispatch.
pub enum AgentRunStart {
    /// A person can name a live agent or a saved definition.
    Device {
        /// The caller's checked request.
        request: AgentRunCreateRequest,
        /// The calling device.
        device_id: DeviceId,
    },
    /// A direct task admitted together with its conversation handle.
    Bridge {
        /// The caller's session.
        session_id: SessionId,
        /// The acting run.
        caller: RunId,
        /// A held conversation or an approved new destination.
        recipient: BridgeRecipient,
        /// The opening message and original receipt key.
        message: BridgeMessage,
        /// Per-task choices.
        task: BridgeTask,
        /// The tools available to this caller, if restricted.
        scope: Option<Arc<BridgeScope>>,
        /// The original calling turn and its permissions.
        cancel: AppendCancellation,
    },
}

/// A handle never creates a new conversation, even when its original owner disappears.
pub enum BridgeRecipient {
    /// An existing, authorized conversation.
    Open(AgentId),
    /// One new conversation with the destination approved before dispatch.
    New(Arc<BridgeOpening>),
}

pub(super) struct BridgeAdmission {
    pub(super) task: BridgeTask,
    pub(super) destination: Option<Arc<BridgeOpening>>,
    pub(super) scope: Option<Arc<BridgeScope>>,
    pub(super) cancel: AppendCancellation,
}

// The session lock spans this read and the child receipt. No two starts can
// spend a single composer choice. A pinned credential or folder change cancels the
// proposal instead of changing the approved destination.
pub(super) async fn check_destination(
    pool: &DatabaseReadPool,
    session_id: SessionId,
    parent: RunId,
    dispatch: &Dispatch,
    destination: Arc<BridgeOpening>,
) -> Result<(), QueueError> {
    if destination
        .pinned_payer
        .as_ref()
        .is_some_and(|payer| dispatch.account != payer.account_id)
        || destination.folder.working_folder.as_ref() != Some(&dispatch.working_folder)
    {
        return Err(QueueError::Canceled);
    }
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        if let Some(payer) = &destination.pinned_payer {
            let current =
                registered_provider_account(&snapshot, &payer.provider, &payer.account_id)?;
            if !payer.same_payer_as(&current) {
                return Err(QueueError::Canceled);
            }
        } else {
            current_registered_account(&snapshot, &destination.resolved.binding.provider_name)?;
        }
        let folder = read_working_folder(&snapshot, &session_id)
            .map_err(|error| QueueError::AgentStart(Box::new(error)))?;
        if folder != destination.folder {
            return Err(QueueError::Canceled);
        }
        if let BridgeChoice::Saved {
            agent,
            picked_on: Some(opening),
        } = &destination.choice
            && QueueItemReader::new(&snapshot).available_agent_pick(session_id, parent, agent)?
                != Some(*opening)
        {
            return Err(QueueError::Canceled);
        }
        Ok(())
    })
    .await
}
