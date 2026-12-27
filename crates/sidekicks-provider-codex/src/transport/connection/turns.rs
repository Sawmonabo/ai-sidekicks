//! Starts and steers wait for their transport receipt once the writer queues them.

use std::time::Duration;

use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;
use tokio_util::sync::CancellationToken;

use super::{CodexAppServerConnection, Dispatch};
use crate::session::errors::CodexError;

impl CodexAppServerConnection {
    /// Sends a turn or review start as [`Self::request_within`] does. If a stop
    /// wins before the writer queues it, returns [`CodexError::TurnWithdrawn`].
    /// Once queued, the run needs the answer to interrupt the actual turn.
    pub(crate) async fn request_turn_start<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        timeout: Duration,
        run_id: RunId,
        withdrawn: &CancellationToken,
        verify: Option<&(dyn Fn() -> Result<(), CodexError> + Send + Sync)>,
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_hooked(
            method,
            params,
            timeout,
            None,
            Some(Dispatch::Run(run_id, withdrawn, verify)),
        )
        .await
    }

    /// A cancelled held answer can be safely returned until the actual
    /// transport queues it. After that even an interrupted flush is uncertain.
    pub(crate) async fn request_held_input<Params: Serialize + Sync>(
        &self,
        method: &str,
        params: &Params,
        timeout: Duration,
        guards: &[&CancellationToken],
        submission: Option<&ContinueDispatch>,
    ) -> Result<Box<RawValue>, CodexError> {
        let Some(submission) = submission else {
            return self
                .request_guarded_start_within(method, params, timeout, guards, None)
                .await;
        };
        let queued = || submission.queued();
        let dispatch = Dispatch::Guarded {
            guards,
            selection: None,
            on_queued: Some(&queued),
        };
        let reply = self
            .request_hooked(method, params, timeout, None, Some(dispatch))
            .await;
        if matches!(reply, Err(CodexError::ProviderRequest { .. })) {
            submission.refused();
        }
        reply
    }
}
