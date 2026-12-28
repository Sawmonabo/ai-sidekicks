//! A restart follows server tasks that have a durable handle. Local copies end with the daemon.
//! A session close and an undo stop the original task and wait for its final row.

use std::time::Duration;

use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_provider::callback_tools::tasks::BackgroundResult;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{HeldCallsSettle, SettleHeldToolCallsParams};

use super::{CodexDriver, internal};

impl CodexDriver {
    /// Settles only open calls. A refused or unanswered stop prevents undoing a running call.
    pub(crate) async fn settle_held_tool_calls(
        &self,
        params: SettleHeldToolCallsParams,
    ) -> Result<(), DriverError> {
        let session = params.session_id;
        let (calls, cause) = match params.settle {
            HeldCallsSettle::Undo { calls } => (calls, ToolCallEndCause::Stopped),
            settle @ (HeldCallsSettle::Closed
            | HeldCallsSettle::Restarted
            | HeldCallsSettle::Stopped) => {
                let calls = self
                    .ports
                    .held_tool_calls
                    .require_port()
                    .map_err(internal)?
                    .read_held_tool_calls(session)
                    .await
                    .map_err(DriverError::Internal)?;
                let cause = match settle {
                    HeldCallsSettle::Closed => ToolCallEndCause::Stopped,
                    HeldCallsSettle::Stopped => ToolCallEndCause::DaemonStop,
                    HeldCallsSettle::Restarted => ToolCallEndCause::DaemonRestart,
                    HeldCallsSettle::Undo { .. } => unreachable!(),
                };
                (calls, cause)
            }
        };
        for held in calls {
            if held.end_cause.is_some()
                || (held.survives_restart && cause == ToolCallEndCause::DaemonRestart)
            {
                continue;
            }
            if let Some(task) = self
                .ports
                .background_tasks
                .find(session, held.task_id.as_str())
            {
                task.request_stop()
                    .await
                    .map_err(|error| DriverError::Internal(error.into()))?;
                tokio::time::timeout(Duration::from_secs(2), task.reported.cancelled())
                    .await
                    .map_err(internal)?;
            } else {
                let delivery = BackgroundResult::Stopped(cause).close(session, &held, None);
                self.ports
                    .inbound_dispatch
                    .require_port()
                    .map_err(internal)?
                    .dispatch(delivery)
                    .await
                    .map_err(DriverError::Internal)?;
            }
        }
        Ok(())
    }
}
