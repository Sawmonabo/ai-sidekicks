//! Model-only controls for calls that the daemon keeps running after returning a handle.

use sidekicks_contracts::provider::tools::{TaskOutputArguments, TaskStopArguments};
pub use sidekicks_provider::callback_tools::tasks::{OUTPUT, STOP};

use super::gate::CallbackToolGate;
use super::group::AgentTool;
use super::session::ToolDescription;

/// These controls accompany the daemon's handles on providers that need them.
pub const TOOLS: [AgentTool; 2] = [
    AgentTool::of::<TaskOutputArguments>(
        ToolDescription {
            name: OUTPUT,
            summary: "Check a background task and get its result if it has finished.",
            body: "Use the task_id returned by the tool. Set wait_seconds to wait up to 10 seconds.",
        },
        CallbackToolGate::Read,
    ),
    AgentTool::of::<TaskStopArguments>(
        ToolDescription {
            name: STOP,
            summary: "Stop a tool call running in the background.",
            body: "Use the task_id returned by the tool that moved to the background.",
        },
        CallbackToolGate::Level,
    ),
];
