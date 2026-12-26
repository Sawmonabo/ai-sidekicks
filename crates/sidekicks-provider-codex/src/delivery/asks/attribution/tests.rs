use rstest::rstest;
use serde_json::json;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_provider::driver::test_registry::new_run_id;

use super::attribute_codex_ask;
use crate::delivery::memory::{CodexBoundChildRun, CodexChildRun, HelperAdmission};
use crate::delivery::rows::test_row_run;
use crate::run::routes::CodexRunBinding;
use crate::server_requests::{
    CodexAskKind, CodexAskOwner, CodexInboundServerRequest, CodexRoutedAskAttribution,
    CodexRoutedMethod,
};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

/// A helper's own conversation, which is its id.
const HELPER_THREAD: &str = "helper-thread";

/// The lead's live turn.
const LEAD_TURN: &str = "lead-turn";

/// The run an ask is expected to land on.
#[derive(Debug)]
enum Expected {
    Helper,
    Lead,
    Refused,
}

// A helper's approval waits under the helper's own run, even when it names the lead's live turn,
// and one from a helper whose run did not start is refused; an ask on the lead's conversation goes
// to the run of the turn it names. Killed by dropping the helper check, so a helper's ask goes to
// the lead's turn (the first three cases), by putting the helper check after the turn check (the
// second), and by dropping the turn check (the last).
#[rstest]
#[case::helper_on_its_own_thread(HELPER_THREAD, None, true, Expected::Helper)]
#[case::helper_naming_the_leads_turn(HELPER_THREAD, Some(LEAD_TURN), true, Expected::Helper)]
#[case::helper_with_no_run(HELPER_THREAD, Some(LEAD_TURN), false, Expected::Refused)]
#[case::lead_on_its_own_thread(TEST_THREAD, Some(LEAD_TURN), true, Expected::Lead)]
#[tokio::test]
async fn a_helpers_ask_is_attributed_to_its_own_run(
    #[case] thread_id: &str,
    #[case] turn_id: Option<&str>,
    #[case] is_helper_bound: bool,
    #[case] expected: Expected,
) {
    let mut session = TestCodexSession::start().await;
    let run_routes = &session.task.run_routes;
    let record = &mut session.task.record;
    let mut lead = test_row_run();
    lead.session_id = record.session_id;
    run_routes.bind_run_delivery(
        lead.run_id,
        CodexRunBinding {
            session_id: lead.session_id,
            binding_id: lead.binding_id.clone(),
            agent_id: lead.agent_id,
            step_bound: None,
        },
    );
    record.add_active_turn(LEAD_TURN.to_owned(), lead.run_id);
    let helper_run_id = new_run_id();
    let helper_binding_id = test_row_run().binding_id;
    bind_codex_helper_run(
        record,
        run_routes,
        HELPER_THREAD.to_owned(),
        CodexChildRun {
            mcp_generation: None,
            admission: is_helper_bound.then(|| HelperAdmission::new(helper_run_id)),
            hook_turn_id: None,
            turn_cap: None,
            role: None,
            bound: is_helper_bound.then_some(CodexBoundChildRun {
                turn_number: None,
                child_run_id: helper_run_id,
                parent_run_id: lead.run_id,
                start_row_event_id: None,
            }),
            agent_id: lead.agent_id,
            binding_id: helper_binding_id.clone(),
            subagent_id: SubagentId::new(HELPER_THREAD.to_owned()).expect("a helper id"),
            parent_tool_call_id: None,
            parent_thread_id: TEST_THREAD.to_owned(),
            multi_agent_version: CodexMultiAgentVersion::V2,
        },
    );
    let params = match turn_id {
        Some(turn_id) => json!({"threadId": thread_id, "turnId": turn_id, "itemId": "item-1"}),
        None => json!({"threadId": thread_id, "itemId": "item-1"}),
    };
    let request = CodexInboundServerRequest {
        request_id: "1".to_owned(),
        wire_id: JsonRpcId::Number(1.into()),
        method: CodexRoutedMethod::CommandExecutionApproval,
        ask_kind: CodexAskKind::Approval,
        params: RawValue::from_string(params.to_string()).expect("the params are JSON"),
    };

    let attribution = attribute_codex_ask(record, run_routes, &request);

    match expected {
        Expected::Helper => assert_eq!(
            attribution,
            CodexRoutedAskAttribution::Attributed {
                owner: CodexAskOwner {
                    run_id: helper_run_id,
                    binding_id: helper_binding_id,
                },
            }
        ),
        Expected::Lead => assert_eq!(
            attribution,
            CodexRoutedAskAttribution::Attributed {
                owner: CodexAskOwner {
                    run_id: lead.run_id,
                    binding_id: lead.binding_id,
                },
            }
        ),
        Expected::Refused => assert!(
            matches!(attribution, CodexRoutedAskAttribution::Refused { .. }),
            "{attribution:?}"
        ),
    }
}
