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
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use super::CodexFrameDelivery;
use crate::delivery::rows::{CodexRow, CodexRowDelivery};
use crate::session::state::CodexSessionRecord;

impl CodexFrameDelivery {
    /// Pairs a handle by its provider call id, without interpreting the server's output as text.
    pub(super) fn background_row(
        &self,
        record: &mut CodexSessionRecord,
        row: &mut CodexRowDelivery,
    ) -> Option<(Arc<BackgroundCall>, HeldToolCall)> {
        let payload = match &row.row {
            CodexRow::Late(LateAppendableRow::AgentToolCallCompleted(payload)) => payload,
            CodexRow::Late(LateAppendableRow::AgentToolCallFailed(failed)) => {
                record.delivery.take_tool_opening(
                    failed.tool_call_id.as_ref()?.as_str(),
                    failed.run_id,
                    &row.binding_id,
                    failed.mcp_server_label.as_ref().map(FreeFormText::as_str),
                );
                return None;
            }
            CodexRow::Late(_) | CodexRow::Thinking(_) => return None,
        };
        let id = payload.tool_call_id.as_ref()?;
        let server = payload.mcp_server_label.as_ref();
        let opening = record
            .delivery
            .take_tool_opening(
                id.as_str(),
                payload.run_id,
                &row.binding_id,
                server.map(FreeFormText::as_str),
            )
            .filter(|opening| opening.event_id.is_some())
            .and_then(|opening| opening.activity)
            .map(|activity| *activity);
        let server = server.or_else(|| opening.as_ref()?.mcp_server_label.as_ref());
        let task = self.dependencies.run_routes.background_tasks.for_call(
            payload.run_id,
            id.as_str(),
            server.map(FreeFormText::as_str),
        )?;
        // An item completion can omit its original name or arguments. Only persist
        // what the provider or authenticated callback first disclosed at handoff.
        let original = opening.as_ref();
        let moved = ToolCallBackgroundedPayload {
            session_id: payload.session_id,
            run_id: payload.run_id,
            tool_name: original.unwrap_or(payload).tool_name.clone(),
            tool_call_id: id.clone(),
            task_id: FreeFormText::new(task.id.clone()).expect("a minted task id"),
            survives_restart: task.survives_restart,
            tool_word: task
                .tool_word
                .as_ref()
                .or(payload.tool_word.as_ref())
                .filter(|_| original.is_none_or(|call| call.tool_word.is_none()))
                .cloned(),
            mcp_server_label: if task.server == DAEMON_TOOL_SERVER_NAME {
                None
            } else {
                server
                    .cloned()
                    .or_else(|| FreeFormText::new(task.server.clone()).ok())
            },
            tool_argument_summary: payload
                .tool_argument_summary
                .as_ref()
                .filter(|_| original.is_none_or(|call| call.tool_argument_summary.is_none()))
                .cloned()
                .map(Some),
            action: payload.action.clone(),
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        };
        let held =
            HeldToolCall::from_backgrounded(&moved, row.binding_id.clone(), opening, None, None);
        row.row = CodexRow::Late(LateAppendableRow::AgentToolCallBackgrounded(moved));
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
            let posted = dispatch.dispatch(delivery).await;
            if let Err(error) = &posted {
                tracing::error!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    task_id = %task.id,
                    "could not record a background tool result"
                );
            }
            calls.finish_reporting(&task.id, posted.is_ok());
        });
    }
}
