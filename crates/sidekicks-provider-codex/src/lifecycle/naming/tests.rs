use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CODEX_NAMING_DEADLINE, Pass, PassFolder, PassRequest, QuietPayer, run_pass};
use crate::pricing::{CodexRecorderPricing, compose_codex_live_pricing};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::errors::CodexError;
use crate::session::side_questions::copy_turn::SessionUsageFiling;
use crate::transport::connection::scripted_service::{ScriptedService, scripted_connection};

mod one_shot;

/// The session's folder, which the title conversation is read and started under.
const FOLDER: &str = "/work/repository";

/// The title conversation the scripted service starts.
const TITLE_THREAD: &str = "title-thread";

/// The session's own model.
const SESSION_MODEL: &str = "gpt-5";

/// How a title pass's start is refused before any turn runs.
enum Refusal {
    /// The config naming the MCP servers could not be read.
    UnreadConfig,
    /// The conversation started under another sandbox.
    WritableSandbox,
}

// Killed by reading past a failed `config/read`, and by dropping the check of the start's sandbox:
// either would start a turn on a conversation not known to be locked down.
#[rstest]
#[case::an_unread_config(Refusal::UnreadConfig)]
#[case::a_writable_sandbox(Refusal::WritableSandbox)]
#[tokio::test(start_paused = true)]
async fn a_title_pass_that_cannot_name_its_servers_or_runs_writable_starts_no_turn(
    #[case] refusal: Refusal,
) {
    let (pass, mut script, _scripted) = start_pass(CancellationToken::new());
    match refusal {
        Refusal::UnreadConfig => {
            let read = script.next_sent().await;
            assert_eq!(read["method"], "config/read");
            script.send(&json!({
                "jsonrpc": "2.0",
                "id": read["id"],
                "error": {"code": -32603, "message": "the config could not be loaded"},
            }));
        }
        Refusal::WritableSandbox => {
            answer_config_read(&mut script).await;
            answer_model_list(&mut script, &[SESSION_MODEL]).await;
            answer_thread_start(&mut script, "workspaceWrite").await;
        }
    }

    assert!(pass.await.expect("the pass's task ends").is_err());
    assert!(
        script.sent.try_recv().is_err(),
        "the pass sent nothing more"
    );
}

fn filing_over(ports: &DriverPorts) -> SessionUsageFiling {
    SessionUsageFiling {
        usage: Arc::clone(&ports.usage),
        session_id: new_session_id(),
        binding_id: mint_runtime_binding_id(),
        provider_account_id: test_provider_account_id(),
        pricing: CodexRecorderPricing::new(compose_codex_live_pricing(ports)),
    }
}

// A title pass over a scripted connection that files nothing, run on its own task until `cancel`
// fires; the script, and the service it runs on, which the caller keeps for the pass's length.
fn start_pass(
    cancel: CancellationToken,
) -> (
    tokio::task::JoinHandle<Result<Option<String>, CodexError>>,
    ScriptedService,
    ScriptedCodexService,
) {
    let scripted = start_scripted_codex_service();
    let filing = filing_over(&DriverPorts::new());
    let service = Arc::clone(&scripted.service);
    let (pass, script) = start_filed_pass(cancel, Some(SESSION_MODEL), filing, service);
    (pass, script, scripted)
}

// A title pass of a session on `session_model` over a scripted connection, its spend filed through
// `filing` with its region read on `service`, run on its own task until `cancel` fires, and the
// script.
fn start_filed_pass(
    cancel: CancellationToken,
    session_model: Option<&str>,
    filing: SessionUsageFiling,
    service: Arc<CodexService>,
) -> (
    tokio::task::JoinHandle<Result<Option<String>, CodexError>>,
    ScriptedService,
) {
    let (connection, script, frames) = scripted_connection();
    let request = PassRequest {
        admission: None,
        hook: None,
        purpose: Pass::Title,
        session_id: filing.session_id,
        service,
        thread_id: Some("thread-1".to_owned()),
        folder: PassFolder::Session(FOLDER.into()),
        session_model: session_model.map(str::to_owned),
        prompt: "Name this.".to_owned(),
    };
    let pass = tokio::spawn(async move {
        let deadline = Instant::now() + CODEX_NAMING_DEADLINE;
        let payer = QuietPayer::prepare(
            &request.service,
            &filing.provider_account_id,
            &request.folder,
        )
        .await?;
        run_pass(
            connection, frames, &request, &payer, filing, &cancel, deadline,
        )
        .await
    });
    (pass, script)
}

// The `config/read` the pass sends first, answered with two MCP servers, one named with a dot.
async fn answer_config_read(script: &mut ScriptedService) {
    let read = script.next_sent().await;
    assert_eq!(read["method"], "config/read");
    assert_eq!(
        read["params"],
        json!({"cwd": FOLDER, "includeLayers": false})
    );
    script.answer(
        &read,
        &json!({
            "config": {
                "model": "gpt-5",
                "mcp_servers": {"docs": {"command": "docs"}, "team.search": {"url": "http://x"}},
            },
            "origins": {},
        }),
    );
}

// The catalog read the pass sends next, answered with `models`.
async fn answer_model_list(script: &mut ScriptedService, models: &[&str]) {
    let listed = script.next_sent().await;
    assert_eq!(listed["method"], "model/list");
    let rows: Vec<Value> = models
        .iter()
        .map(|id| json!({"id": id, "displayName": id, "hidden": false}))
        .collect();
    script.answer(&listed, &json!({"data": rows, "nextCursor": null}));
}

// The start of the title conversation answered as running under `sandbox_type` on the session's
// model at the priority tier, as Codex resolves them, and the start as sent.
async fn answer_thread_start(script: &mut ScriptedService, sandbox_type: &str) -> Value {
    let started = script.next_sent().await;
    assert_eq!(started["method"], "thread/start");
    script.answer(
        &started,
        &json!({
            "thread": {"id": TITLE_THREAD, "sessionId": "codex-session"},
            "sandbox": {"type": sandbox_type, "networkAccess": false},
            "model": SESSION_MODEL,
            "serviceTier": "priority",
        }),
    );
    started
}

// Every config key Codex's own terminal sets on a throwaway structured conversation, with the two
// servers the config read named disabled.
fn locked_down_config() -> Value {
    json!({
        "features.apps": false,
        "features.code_mode": false,
        "features.code_mode_only": false,
        "features.context_management": false,
        "features.current_time_reminder": false,
        "features.deferred_executor": false,
        "features.enable_fanout": false,
        "features.goals": false,
        "features.hooks": false,
        "features.image_generation": false,
        "features.memories": false,
        "memories.use_memories": false,
        "memories.generate_memories": false,
        "features.multi_agent": false,
        "features.multi_agent_v2": false,
        "features.plugins": false,
        "features.request_permissions_tool": false,
        "features.shell_snapshot": false,
        "features.shell_tool": false,
        "features.standalone_web_search": false,
        "features.token_budget": false,
        "features.tool_suggest": false,
        "features.unified_exec": false,
        "features.view_image": false,
        "cloud.skills.enabled": false,
        "skills.include_instructions": false,
        "tools.experimental_request_user_input.enabled": false,
        "tools.update_plan.enabled": false,
        "web_search": "disabled",
        "default_permissions": ":read-only",
        "mcp_servers": {"docs": {"enabled": false}, "team.search": {"enabled": false}},
    })
}
