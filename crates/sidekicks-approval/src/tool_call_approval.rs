//! Whether a tool server's tool call the daemon runs itself asks before it runs: the daemon's own
//! reading of the binding's approval mode, since no provider takes part in the call, against the
//! tool's own annotations.

use sidekicks_contracts::mcp::server::McpApprovalMode;
use sidekicks_workflow::runs::step_action::McpToolAnnotations;

/// Whether a call under `approval_mode` asks: `approve` never, `prompt` always, `writes` unless the
/// tool is marked read-only, and `auto` unless it is marked read-only, or both non-destructive and
/// closed-world. A tool marked destructive asks under `auto` whatever else it claims, and a missing
/// destructive or open-world mark counts as set.
pub(crate) fn requires_tool_call_approval(
    approval_mode: McpApprovalMode,
    annotations: McpToolAnnotations,
) -> bool {
    let is_read_only = annotations.read_only_hint.unwrap_or(false);
    match approval_mode {
        McpApprovalMode::Auto => requires_approval_unless_marked_safe(annotations, is_read_only),
        McpApprovalMode::Prompt => true,
        McpApprovalMode::Writes => !is_read_only,
        McpApprovalMode::Approve => false,
    }
}

// The `auto` reading: a destructive mark asks, then a read-only mark runs, then a call asks
// unless it is marked both non-destructive and closed-world.
fn requires_approval_unless_marked_safe(
    annotations: McpToolAnnotations,
    is_read_only: bool,
) -> bool {
    if annotations.destructive_hint == Some(true) {
        return true;
    }
    if is_read_only {
        return false;
    }
    annotations.destructive_hint.unwrap_or(true) || annotations.open_world_hint.unwrap_or(true)
}
