//! A machine view shares the local socket but never follows it to a new
//! connection. Only the service negotiates and owns the remote channel.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt as _;
use sidekicks_contracts::jsonrpc::message::MachineRoute;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::machine::connection::{
    MachineConnectionReconnect, MachineConnectionReconnectRequest, MachineConnectionState,
    MachineConnectionSubscribe, MachineConnectionSubscribeRequest,
};
use sidekicks_contracts::wire::integer::SafeInt;
use tokio_util::sync::CancellationToken;

use super::{ClientError, JsonRpcClient, LinkFault, LinkShared, ShellQueues, Subscription};

/// A selection and its status stream. Dropping it retires even cloned handles.
pub struct MachineSelection {
    client: JsonRpcClient,
    status: Subscription<MachineConnectionState>,
}

pub(super) struct Selection {
    pub(super) link: Arc<LinkShared>,
    pub(super) shells: ShellQueues,
    id: SubscriptionId,
    generation: AtomicU64,
    stop: CancellationToken,
}

impl JsonRpcClient {
    /// Select a machine on this local connection. A selected machine cannot
    /// open another selection.
    pub async fn select_machine(
        &self,
        request: &MachineConnectionSubscribeRequest,
        stop: CancellationToken,
    ) -> Result<MachineSelection, ClientError> {
        if self.selected.is_some() {
            return Err(ClientError::not_connected(LinkFault::Closed));
        }
        let link = self.current_link()?;
        let (_, status) = self
            .issue_subscription::<MachineConnectionSubscribe>(request, Some(&link))
            .await?;
        let client = Self {
            shared: Arc::clone(&self.shared),
            selected: Some(Arc::new(Selection {
                id: status.subscription_id(),
                link,
                generation: AtomicU64::new(0),
                stop,
                shells: ShellQueues::default(),
            })),
        };
        Ok(MachineSelection { client, status })
    }

    /// Wake the selected service connection on its owning local transport.
    pub async fn reconnect_machine(&self) -> Result<(), ClientError> {
        let selection = self
            .selected
            .as_ref()
            .filter(|selection| !selection.stop.is_cancelled())
            .ok_or_else(|| ClientError::not_connected(LinkFault::Closed))?;
        Self::from_shared(Arc::clone(&self.shared))
            .call_current_on::<MachineConnectionReconnect>(
                &MachineConnectionReconnectRequest {
                    subscription_id: selection.id,
                },
                &selection.link,
            )
            .await?;
        Ok(())
    }
}

impl Selection {
    pub(super) fn route(&self, current_link_only: bool) -> Result<MachineRoute, ClientError> {
        if self.stop.is_cancelled() {
            return Err(ClientError::not_connected(LinkFault::Closed));
        }
        let generation = SafeInt::new(self.generation.load(Ordering::Acquire))
            .ok_or_else(|| ClientError::not_connected(LinkFault::Closed))?;
        Ok(MachineRoute {
            subscription_id: self.id,
            generation,
            current_link_only,
        })
    }
}

impl MachineSelection {
    /// The selected handle. Calls can start after a connected state arrives.
    pub fn client(&self) -> &JsonRpcClient {
        &self.client
    }

    /// Observe the next transition, retiring stale routing before reporting it.
    pub async fn next_state(&mut self) -> Option<Result<MachineConnectionState, ClientError>> {
        let next = self.status.next().await;
        self.set_generation(match &next {
            Some(Ok(MachineConnectionState::Connected { generation, .. })) => generation.get(),
            _ => 0,
        });
        next
    }

    fn set_generation(&self, value: u64) {
        if let Some(selection) = &self.client.selected {
            selection.generation.store(value, Ordering::Release);
        }
    }
}

impl Drop for MachineSelection {
    fn drop(&mut self) {
        if let Some(selection) = &self.client.selected {
            selection.stop.cancel();
        }
    }
}
