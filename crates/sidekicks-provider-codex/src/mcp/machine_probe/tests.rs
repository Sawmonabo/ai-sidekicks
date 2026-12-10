use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use tokio::time::Instant;

use super::{CodexMcpProbeSite, CodexProbedServer, CodexProbedServerStart, probe_site};
use crate::DESCRIPTOR;
use crate::service::supervisor::test_service::start_scripted_codex_service;
use crate::transport::connection::scripted_service::scripted_connection;

/// The conversation the scripted service opens.
const THREAD: &str = "probe-thread";

// A plugin's server the requirements refuse as the probe would send it is never sent, never
// waited for and never listed: it reads switched off at once. Killed by sending the refused entry,
// by waiting the ceiling for it, and by asking Codex its status.
#[tokio::test(start_paused = true)]
async fn a_refused_plugin_server_is_not_sent_and_reads_switched_off_at_once() {
    let scripted = start_scripted_codex_service();
    let (connection, mut script, frames) = scripted_connection();
    let refused = McpServerBindingRef::Plugin {
        provider: DESCRIPTOR.provider_id(),
        scope_ref: PluginToken::new("tools".to_owned()).expect("a plugin name"),
        server_name: McpServerName::new("search".to_owned()).expect("a name"),
    };
    let site = CodexMcpProbeSite {
        folder: PathBuf::from("/work/app"),
        servers: vec![CodexProbedServer {
            binding: refused.clone(),
            start: CodexProbedServerStart::Sent(serde_json::Map::from_iter([(
                "command".to_owned(),
                json!("search-server"),
            )])),
            startup_timeout: Duration::from_secs(30),
            is_kept_out: true,
        }],
        switched_off_names: Vec::new(),
        switched_off_plugin_keys: Vec::new(),
    };
    let began = Instant::now();
    let answering = async {
        let start = script.next_sent().await;
        assert_eq!(start["method"], "thread/start");
        assert_eq!(start["params"]["config"]["mcp_servers"], json!({}));
        script.answer(
            &start,
            &json!({"thread": {"id": THREAD, "sessionId": "session-1"}}),
        );
    };

    let (readings, ()) = tokio::join!(
        probe_site(&scripted.service, connection, frames, &site),
        answering
    );

    assert!(began.elapsed() < Duration::from_secs(1), "the probe waited");
    let readings = readings.expect("the probe reads without a list");
    let [reading] = readings.as_slice() else {
        panic!("one reading");
    };
    assert_eq!(reading.binding, refused);
    assert_eq!(reading.reading, McpServerReading::SwitchedOff);
}
