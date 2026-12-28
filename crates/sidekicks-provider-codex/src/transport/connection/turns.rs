//! Starts and steers wait for their transport receipt once the writer queues them.

use std::time::Duration;

use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::run::posture::opening::OpeningWrite;
use tokio_util::sync::CancellationToken;

use super::{CodexAppServerConnection, Dispatch};
use crate::session::errors::CodexError;

/// Keep the actual recipient and payer through socket backpressure.
pub(crate) struct TurnChecks {
    /// The check for any tool grants addressed to this exact thread.
    pub(super) bridge: Option<Box<dyn Fn() -> Result<(), CodexError> + Send + Sync>>,
    /// A one-shot authorization for the selected payer.
    pub(super) opening: Option<OpeningWrite>,
}

impl TurnChecks {
    /// Bind these checks while the service lease pins the process to this account.
    pub(crate) fn new(
        run_id: RunId,
        delivery: RunDelivery,
        payer: &ProviderAccountId,
        recipient: Option<impl Fn(&BridgeGrant) -> bool + Send + Sync + 'static>,
    ) -> Self {
        Self {
            opening: delivery.opening_on(payer),
            bridge: recipient.map(|check| {
                Box::new(move || {
                    if delivery.grants().iter().all(&check) {
                        Ok(())
                    } else {
                        Err(CodexError::TurnWithdrawn { run_id })
                    }
                }) as _
            }),
        }
    }
}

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
        checks: &TurnChecks,
    ) -> Result<Box<RawValue>, CodexError> {
        self.request_hooked(
            method,
            params,
            timeout,
            None,
            Some(Dispatch::Run(run_id, withdrawn, checks)),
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
