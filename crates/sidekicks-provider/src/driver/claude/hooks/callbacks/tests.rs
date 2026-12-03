use std::sync::Mutex;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRequestRoute, route_claude_request};
use crate::driver::claude::hooks::helper_limit::ClaudeHelperLimit;
use crate::driver::claude::hooks::helper_steers::ClaudeHelperSteers;
use crate::driver::claude::hooks::pause::{ClaudeHookAnswer, ClaudeRunPauses};
use crate::driver::claude::hooks::registration::ClaudeHookCallback as RegisteredHook;
use crate::driver::claude::session::transport::inbound::{
    ClaudeHookCallback, ClaudeInboundRequest, ClaudeInboundRequestBody, ClaudeInboundRequestEvent,
};
use crate::driver::test_registry::fixed_session_id;
mod edit_copies;

// Routes one callback of `hook` whose whole input is `input`; the callback names no tool call of
// its own.
fn route_hook_input(
    hook: RegisteredHook,
    pauses: &Mutex<ClaudeRunPauses>,
    helpers: &Mutex<ClaudeHelperLimit>,
    input: &Value,
    request_id: &str,
) -> ClaudeRequestRoute {
    let event = ClaudeInboundRequestEvent::Request(ClaudeInboundRequest {
        request_id: request_id.to_owned(),
        body: ClaudeInboundRequestBody::HookCallback(ClaudeHookCallback {
            callback_id: Some(hook.id().to_owned()),
            tool_use_id: None,
            input: Some(RawValue::from_string(input.to_string()).expect("a JSON input")),
        }),
    });
    route_claude_request(
        event,
        &fixed_session_id(),
        Some(PermissionLevel::Sandboxed),
        &mut lock(pauses),
        &mut lock(helpers),
        &mut ClaudeHelperSteers::default(),
    )
}

fn answer_value(answer: &ClaudeHookAnswer) -> Value {
    serde_json::to_value(answer).expect("an answer serializes")
}
