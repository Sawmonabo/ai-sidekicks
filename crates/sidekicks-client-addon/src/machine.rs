//! One local subscription per desktop selection. All calls, streams and pane
//! inputs of the child use its selected client on the parent's exact socket.

use std::collections::HashMap;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use napi::threadsafe_function::ThreadsafeFunction;
use napi_derive::napi;
use serde_json::Value;
use sidekicks_client::daemon_connection::DaemonConnection;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::connection::{
    MachineConnectionState, MachineConnectionSubscribeRequest,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{DaemonClient, wire_error};

/// The view of the selected machine, or the refusal from the local service.
#[napi(object, object_from_js = false)]
pub struct MachineSelectionOutcome {
    /// Use only for operations addressed to the selected machine.
    pub client: Option<DaemonClient>,
    /// The wire error if the selection could not open.
    pub error: Option<Value>,
}

impl DaemonClient {
    /// Keep the local connection or the selected machine's subscription alive until close.
    pub(super) fn new(
        client: JsonRpcClient,
        connection: Option<DaemonConnection>,
        selection: Option<DropGuard>,
    ) -> Self {
        Self {
            client,
            connection: tokio::sync::Mutex::new(connection),
            selection: tokio::sync::Mutex::new(selection),
            calls: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_stream_id: AtomicU32::new(0),
        }
    }
}

#[napi]
impl DaemonClient {
    /// Ask the local service for an authenticated view. Its state is reported
    /// until the selection ends, even if no ordinary call is in progress.
    #[napi]
    pub async fn select_machine(
        &self,
        request: Value,
        on_state: ThreadsafeFunction<Value, (), Value, napi::Status, false>,
    ) -> napi::Result<MachineSelectionOutcome> {
        // A decode error can quote the supplied account or machine identity.
        let Ok(request) = serde_json::from_value::<MachineConnectionSubscribeRequest>(request)
        else {
            return Err(napi::Error::from_reason(
                "the machine selection is malformed",
            ));
        };
        let stop = CancellationToken::new();
        let mut selected = match self.client.select_machine(&request, stop.clone()).await {
            Err(error) => {
                return Ok(MachineSelectionOutcome {
                    client: None,
                    error: Some(wire_error(&error)),
                });
            }
            Ok(selected) => selected,
        };
        let child = Self::new(
            selected.client().clone(),
            None,
            Some(stop.clone().drop_guard()),
        );
        tokio::spawn(async move {
            let _ended = stop
                .run_until_cancelled(async {
                    loop {
                        let state = match selected.next_state().await {
                            Some(Ok(state)) => state,
                            failure => MachineConnectionState::Refused {
                                code: failure
                                    .and_then(Result::err)
                                    .and_then(|error| {
                                        sidekicks_client::untyped_call::wire_error(&error).data
                                    })
                                    .and_then(|data| NonEmptyText::new(data.refusal))
                                    .unwrap_or_else(|| {
                                        NonEmptyText::new(
                                            RefusalCode::ConnectionUnavailable.as_str().to_owned(),
                                        )
                                        .expect("a refusal code has text")
                                    }),
                            },
                        };
                        let refused = matches!(state, MachineConnectionState::Refused { .. });
                        let event =
                            serde_json::to_value(state).expect("a machine state writes as JSON");
                        if on_state.call_async(event).await.is_err() || refused {
                            break;
                        }
                    }
                })
                .await;
        });
        Ok(MachineSelectionOutcome {
            client: Some(child),
            error: None,
        })
    }

    /// Retry the selected destination. A closed selection cannot be revived.
    #[napi]
    pub async fn reconnect(&self) -> napi::Result<()> {
        self.client
            .reconnect_machine()
            .await
            .map_err(|error| napi::Error::from_reason(error.to_string()))
    }
}
