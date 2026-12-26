use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::mcp::server::{
    McpServerBindingRef, McpServerName, McpServerStatus, McpToolDescription,
};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::mcp_server::status::McpServerReading;

use super::{ClaudeMcpProbeHome, ClaudeMcpProbeProcessRequest, loaded_statuses};
use crate::DESCRIPTOR;
use crate::account::credentials::SECURE_STORAGE_FOLDER_VARIABLE;
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::starts::ScriptedStarts;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;

#[tokio::test(start_paused = true)]
async fn a_failed_server_reports_its_error_without_credentials() {
    let starts = ScriptedStarts::default();
    let channel = Arc::new(ScriptedChannel::default());
    channel.answer(
        "mcp_status",
        ScriptedAnswer::Reply(json!({"mcpServers": [
            {"name": "tracker", "status": "pending"}
        ]})),
    );
    channel.answer(
        "mcp_status",
        ScriptedAnswer::Reply(json!({"mcpServers": [{
            "name": "tracker",
            "status": "failed",
            "config": {
                "type": "http",
                "headers": {"Authorization": "Bearer config-header-secret"}
            },
            "error": "SSE error: Authorization: Bearer error-bearer-secret at \
                      https://alice:hunter2-userinfo@mcp.example.com/sse",
            "tools": [
                {"name": "search", "description": "Searches the tracker's issues"},
                {"name": "file"}
            ]
        }]})),
    );
    starts.script_mcp_probe(Arc::clone(&channel));
    let data = tempfile::tempdir().expect("a data folder");
    let store = ReadFolder::create(data.path(), None, &[DESCRIPTOR.id])
        .await
        .expect("the probe's credential store");
    let process = starts
        .start_mcp_probe(ClaudeMcpProbeProcessRequest {
            guest: None,
            environment: vec![(
                SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
                store.path().to_string_lossy().into_owned(),
            )],
            arguments: Vec::new(),
            working_folder: store.path().to_owned(),
            home: ClaudeMcpProbeHome::Personal(store.selection()),
        })
        .await
        .expect("the process starts");
    let binding = McpServerBindingRef::User {
        provider: DESCRIPTOR.provider_id(),
        server_name: McpServerName::new("tracker".to_owned()).expect("a server name"),
    };
    let answer = process
        .channel
        .send_control_request(ClaudeControlRequest::McpStatus {})
        .await
        .expect("the first reply");
    let reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
    let readings = loaded_statuses(&*process.channel, &reply, &[&binding])
        .await
        .expect("the probe reads");
    process.channel.close().await;
    store.remove().await;
    let [reading] = readings.as_slice() else {
        panic!("one reading: {readings:?}");
    };
    assert_eq!(
        reading.reading,
        McpServerReading::Observed(McpServerStatus::Failed)
    );
    let text = reading
        .failure_text
        .as_deref()
        .expect("the error text is kept");
    assert!(text.contains("Authorization: ***"), "{text}");
    for secret in [
        "error-bearer-secret",
        "hunter2-userinfo",
        "config-header-secret",
    ] {
        assert!(
            !format!("{readings:?}").contains(secret),
            "{secret} is kept"
        );
    }
    let tools: Vec<(&str, Option<&str>)> = reading
        .tools
        .iter()
        .map(|tool| {
            (
                tool.name.as_str(),
                tool.description.as_ref().map(McpToolDescription::as_str),
            )
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("search", Some("Searches the tracker's issues")),
            ("file", None)
        ]
    );
}
