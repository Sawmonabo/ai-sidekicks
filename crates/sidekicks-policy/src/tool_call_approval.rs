//! The approval decision shared by provider hooks, permission asks and workflow tool calls.

use std::sync::{Arc, Weak};

use sidekicks_contracts::mcp::server::McpApprovalMode;

/// The refusal for a call that needs approval at a level that never asks.
pub const ASKING_TOOL_REFUSAL: &str =
    "This tool asks before it runs, and Sandboxed never asks, so it did not run.";

/// The lifetime of a single server declaration. A later declaration under the same name
/// cannot revive calls queued before the original was removed.
#[derive(Clone, Debug)]
pub struct McpBindingLifetime(Weak<()>);

impl McpBindingLifetime {
    /// The binding owner keeps the only strong reference until removal.
    pub fn new(owner: &Arc<()>) -> Self {
        Self(Arc::downgrade(owner))
    }

    /// Whether the original declaration can still authorize this call.
    pub fn is_current(&self) -> bool {
        self.0.strong_count() != 0
    }
}

impl PartialEq for McpBindingLifetime {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for McpBindingLifetime {}

/// The safety hints a server supplied for one tool. An absent hint makes no promise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    /// Whether the tool only reads.
    #[serde(alias = "readOnly")]
    pub read_only_hint: Option<bool>,
    /// Whether the tool can destroy data.
    #[serde(alias = "destructive")]
    pub destructive_hint: Option<bool>,
    /// Whether the tool can interact with the open world.
    #[serde(alias = "openWorld")]
    pub open_world_hint: Option<bool>,
}

/// Whether a call under `approval_mode` asks: `approve` never, `prompt` always, `writes` unless the
/// tool is marked read-only, and `auto` unless it is marked read-only, or both non-destructive and
/// closed-world. A tool marked destructive asks under `auto` whatever else it claims, and a missing
/// destructive or open-world mark counts as set.
pub fn requires_tool_call_approval(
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
