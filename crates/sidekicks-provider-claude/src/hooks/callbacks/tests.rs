use std::sync::Mutex;

use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::test_registry::fixed_session_id;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeRequestRoute, route_claude_request};
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::pause::{ClaudeHookAnswer, ClaudeRunPauses};
use crate::hooks::registration::ClaudeHookCallback as RegisteredHook;
use crate::session::transport::inbound::{
    ClaudeHookCallback, ClaudeInboundRequest, ClaudeInboundRequestBody, ClaudeInboundRequestEvent,
    ClaudeInboundRequestId,
};
mod edit_copies;

// Routes one callback of `hook` whose whole input is `input`; the callback names no tool call of
// its own.
fn route_hook_input(
    hook: RegisteredHook,
    pauses: &Mutex<ClaudeRunPauses>,
    input: &Value,
    request_id: &str,
) -> ClaudeRequestRoute {
    route_claude_request(
        hook_event(hook, input, request_id),
        &fixed_session_id(),
        Some(PermissionLevel::Sandboxed),
        None,
        &mut lock(pauses),
        &mut ClaudeHelperSteers::default(),
        |_| (None, false),
    )
    .0
}

// One callback of `hook` whose whole input is `input`, naming no tool call of its own.
fn hook_event(hook: RegisteredHook, input: &Value, request_id: &str) -> ClaudeInboundRequestEvent {
    ClaudeInboundRequestEvent::Request(ClaudeInboundRequest {
        request_id: ClaudeInboundRequestId::new(request_id.to_owned()),
        body: ClaudeInboundRequestBody::HookCallback(ClaudeHookCallback {
            callback_id: Some(hook.id().to_owned()),
            tool_use_id: None,
            input: Some(RawValue::from_string(input.to_string()).expect("a JSON input")),
        }),
    })
}

// A helper's own `Agent` call asking `high` while its hook reports the helper itself at `medium`,
// a helper's hook reporting no level, then the lead's hook reporting one. Half of the agent tree's
// effort test: killed by the call's asked effort read in place of the hook input's level, by the
// hook's level written into the call's asked effort, by a helper's absent level reported as no
// reading, and by the lead's own level read as a helper's.
#[test]
fn a_helpers_own_hook_reports_the_level_it_runs_at_and_the_leads_reports_none() {
    let route_pre_tool = |input: &Value| {
        route_claude_request(
            hook_event(RegisteredHook::PauseBeforeTool, input, "r1"),
            &fixed_session_id(),
            Some(PermissionLevel::Sandboxed),
            None,
            &mut ClaudeRunPauses::default(),
            &mut ClaudeHelperSteers::default(),
            |_| (None, false),
        )
    };
    let (route, helper_effort) = route_pre_tool(&json!({
        "agent_id": "helper-1",
        "tool_name": "Agent",
        "tool_use_id": "toolu_1",
        "tool_input": { "prompt": "look", "effort": "high" },
        "effort": { "level": "medium" },
    }));
    let helper_effort = helper_effort.expect("a helper's hook reports its effort");
    assert_eq!(helper_effort.agent_id, "helper-1");
    assert_eq!(
        helper_effort.effort.as_ref().map(FreeFormText::as_str),
        Some("medium")
    );
    let ClaudeRequestRoute::CheckHelperStart { helper_call, .. } = route else {
        panic!("a helper's start routes to its start check");
    };
    let asked = helper_call.and_then(|call| call.effort);
    assert_eq!(asked.as_ref().map(FreeFormText::as_str), Some("high"));

    let (_, levelless) = route_pre_tool(&json!({
        "agent_id": "helper-2",
        "tool_name": "Read",
        "tool_input": { "file_path": "/tmp/a" },
    }));
    let levelless = levelless.expect("a helper's hook with no level still reports");
    assert_eq!(levelless.effort, None);

    let (_, lead_effort) = route_pre_tool(&json!({
        "tool_name": "Read",
        "tool_input": { "file_path": "/tmp/a" },
        "effort": { "level": "high" },
    }));
    assert_eq!(lead_effort, None);
}

fn answer_value(answer: &ClaudeHookAnswer) -> Value {
    serde_json::to_value(answer).expect("an answer serializes")
}
