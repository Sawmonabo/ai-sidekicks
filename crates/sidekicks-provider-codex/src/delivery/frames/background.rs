//! Codex's completion carries the handle. Write it in order on the original call, then close
//! the call on its own binding when the daemon has the real result.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::event::declared_variants::{
    ToolCallBackgroundedPayload, ToolCallEndCause,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::callback_tools::tasks::{BackgroundCall, BackgroundResult};
use sidekicks_provider::port::held_tool_calls::HeldToolCall;
use sidekicks_provider::run::delivery::LateAppendableRow;

use super::CodexFrameDelivery;
use crate::delivery::rows::{CodexRow, CodexRowDelivery};
use crate::session::state::CodexSessionRecord;

impl CodexFrameDelivery {
    /// Pairs a handle by its provider call id, without interpreting the server's output as text.
    pub(super) fn background_row(
        &self,
        row: &mut CodexRowDelivery,
    ) -> Option<(Arc<BackgroundCall>, HeldToolCall)> {
        let CodexRow::Late(LateAppendableRow::AgentToolCallCompleted(payload)) = &row.row else {
            return None;
        };
        let task = self
            .dependencies
            .run_routes
            .background_tasks
            .for_call(payload.run_id, payload.tool_call_id.as_ref()?.as_str())?;
        let held = HeldToolCall {
            binding_id: row.binding_id.clone(),
            run_id: payload.run_id,
            tool_call_id: task.tool_call_id.clone(),
            tool_name: payload.tool_name.clone(),
            task_id: FreeFormText::new(task.id.clone()).expect("a minted task id"),
            survives_restart: task.survives_restart,
            invoked_at: None,
            end_cause: None,
        };
        row.row = CodexRow::Late(LateAppendableRow::AgentToolCallBackgrounded(
            ToolCallBackgroundedPayload {
                session_id: payload.session_id,
                run_id: held.run_id,
                tool_name: held.tool_name.clone(),
                tool_call_id: held.tool_call_id.clone(),
                task_id: held.task_id.clone(),
                survives_restart: held.survives_restart,
                source_epoch: None,
                source_position: None,
                content_length: None,
                content_encoding: None,
            },
        ));
        Some((task, held))
    }

    /// Waits off the frame reader so the caller can continue its turn.
    pub(super) fn follow_task(
        &self,
        record: &CodexSessionRecord,
        task: Arc<BackgroundCall>,
        held: HeldToolCall,
    ) {
        let calls = Arc::clone(&self.dependencies.run_routes.background_tasks);
        let dispatch = Arc::clone(&self.dependencies.dispatch);
        record.service.dependencies().tasks.spawn(async move {
            let outcome = task.wait().await;
            // Only startup can distinguish a requested stop from an ordinary restart.
            if matches!(
                &*outcome,
                BackgroundResult::Stopped(ToolCallEndCause::DaemonStop)
            ) {
                return;
            }
            let duration = u64::try_from(task.started.elapsed().as_millis())
                .ok()
                .and_then(SafeInt::new);
            let delivery = outcome.close(task.session_id, &held, duration);
            if let Err(error) = dispatch.dispatch(delivery).await {
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    task_id = %task.id,
                    "could not record a background tool result"
                );
            }
            calls.reported(&task.id);
        });
    }
}
