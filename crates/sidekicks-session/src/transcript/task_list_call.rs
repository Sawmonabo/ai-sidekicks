//! Native task operations are left out of both transcript windows and the live stream.

use serde_json::Value;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
/// The issuing provider marks each end of a native call, even across page boundaries.
pub fn is_task_list_call(event: &EventEnvelope) -> bool {
    event.payload.get("taskList").and_then(Value::as_bool) == Some(true)
        && matches!(
            SessionEventType::from_wire_name(event.event_type.as_str()),
            Some(
                SessionEventType::AgentToolCallInvoked
                    | SessionEventType::AgentToolCallCompleted
                    | SessionEventType::AgentToolCallFailed
            )
        )
}
