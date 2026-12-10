//! The callback-tool host's record of each settled call to one of the daemon's own tools: one
//! line in the service log. The row the screen shows for the call is the provider's own tool row,
//! which its driver's stream writes, and a call a card decided leaves its approval rows, so no
//! row is written here.

use futures::FutureExt as _;
use futures::future::{BoxFuture, ready};
use sidekicks_provider::callback_tools::host::{
    CallbackToolActivityDisposition, CallbackToolActivityRecord, CallbackToolActivitySink,
    CallbackToolPortError,
};

/// Logs each settled call once, as one line with its session, run, tool, call id, how it settled
/// and how it was adjudicated: a completed call at info, any other at warn. The session links a
/// completed call names are written by the tools that make them.
pub(crate) struct CallbackToolActivityLog;

impl CallbackToolActivitySink for CallbackToolActivityLog {
    fn record<'a>(
        &'a self,
        record: &'a CallbackToolActivityRecord,
    ) -> BoxFuture<'a, Result<(), CallbackToolPortError>> {
        let disposition: &'static str = record.disposition.into();
        let approval_basis: Option<&'static str> = record.approval_basis.map(Into::into);
        match record.disposition {
            CallbackToolActivityDisposition::Completed => tracing::info!(
                session_id = %record.session_id,
                run_id = %record.run_id,
                tool = record.tool_name.as_str(),
                tool_call_id = record.tool_call_id.as_str(),
                disposition,
                approval_basis,
                "a call to one of the daemon's own tools settled"
            ),
            CallbackToolActivityDisposition::DeniedByPolicy
            | CallbackToolActivityDisposition::DeniedNoSeam
            | CallbackToolActivityDisposition::FailedUnknownTool
            | CallbackToolActivityDisposition::FailedInvalidArguments
            | CallbackToolActivityDisposition::FailedSupersededBinding
            | CallbackToolActivityDisposition::FailedInExecution => tracing::warn!(
                session_id = %record.session_id,
                run_id = %record.run_id,
                tool = record.tool_name.as_str(),
                tool_call_id = record.tool_call_id.as_str(),
                disposition,
                approval_basis,
                "a call to one of the daemon's own tools settled"
            ),
        }
        ready(Ok(())).boxed()
    }
}
