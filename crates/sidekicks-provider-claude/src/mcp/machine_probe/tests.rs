use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{
    McpServerBindingRef, McpServerName, McpServerStatus, McpToolDescription,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::{McpProbeReading, McpProbeTarget};
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tempfile::TempDir;

use super::{ClaudeMcpProbeSources, ClaudeProbePlan, plan_claude_probe, probe_claude_mcp_servers};
use crate::DESCRIPTOR;
use crate::mcp::config::ClaudePersonConfigFiles;
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::starts::ScriptedStarts;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;

// A home whose `.claude.json` declares each of `servers` as a `user` server.
fn home_declaring(servers: &Value) -> TempDir {
    let home = tempfile::tempdir().expect("a test home");
    std::fs::write(
        home.path().join(".claude.json"),
        json!({ "mcpServers": servers }).to_string(),
    )
    .expect("the config is written");
    home
}

// The `user` server `name`, as the composition targets it.
fn user_target(name: &str) -> McpProbeTarget {
    let binding = McpServerBindingRef::User {
        provider: DESCRIPTOR.provider_id(),
        server_name: McpServerName::new(name.to_owned()).expect("a server name"),
    };
    match plan_claude_probe(&binding, &[]) {
        Some(ClaudeProbePlan::Probe(target)) => target,
        Some(ClaudeProbePlan::Withheld(_)) | None => panic!("a user binding is probed"),
    }
}

// Probes `targets` declared in `home`, or among `organization_entries`, with no root attached,
// through `starts`.
async fn probe(
    starts: &dyn ClaudeProcessStarts,
    home: &Path,
    environment: Vec<(String, String)>,
    has_managed_mcp_file: bool,
    targets: &[McpProbeTarget],
    organization_entries: &BTreeMap<McpServerName, Map<String, Value>>,
) -> Result<Vec<McpProbeReading>, DriverError> {
    probe_claude_mcp_servers(
        &ClaudeMcpProbeSources {
            guest: None,
            starts,
            environment,
            provider_account_id: test_provider_account_id(),
            has_managed_mcp_file,
            person: &ClaudePersonConfigFiles::resolve(&[], home).await,
            plugin_home: home,
            plugin_roots: &[],
            attached_roots: &[],
            managed_mcp_servers: None,
            organization_entries,
        },
        targets,
    )
    .await
}

// A server the set's reply names in its errors reads `failed` with the error text, its
// credentials scrubbed, while the declaration went out whole so the server could start.
// Killed by the errors leg dropped (the server reads `starting`) and by the raw text kept.
#[tokio::test]
async fn a_set_error_reads_failed_with_its_credentials_scrubbed() {
    let home = home_declaring(&json!({
        "tracker": {
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": { "Authorization": "Bearer config-header-secret" }
        }
    }));
    let starts = ScriptedStarts::default();
    let channel = Arc::new(ScriptedChannel::default());
    channel.answer(
        "mcp_set_servers",
        ScriptedAnswer::Reply(json!({
            "added": [],
            "removed": [],
            "errors": {
                "tracker": "SSE error: Authorization: Bearer error-bearer-secret at \
                            https://alice:hunter2-userinfo@mcp.example.com/sse"
            }
        })),
    );
    starts.script_mcp_probe(Arc::clone(&channel));

    let readings = probe(
        &starts,
        home.path(),
        Vec::new(),
        false,
        &[user_target("tracker")],
        &BTreeMap::new(),
    )
    .await
    .expect("the probe reads");

    let requests = channel.control_requests();
    assert_eq!(requests[0]["subtype"], "mcp_set_servers");
    assert_eq!(
        requests[0]["servers"]["tracker"],
        json!({
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": { "Authorization": "Bearer config-header-secret" }
        })
    );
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
}

// The sent entry carries each `${VAR}` filled from the probe's environment, a set value even
// when empty before its default, and a variable with neither left as written; a credential
// variable reaches a program's environment but reads empty, its default ignored, in a remote
// server's address and headers. Killed by the entry sent unexpanded, by a default taken over a
// set empty value, by an unset variable sent empty, and by the blanking dropped or applied to the
// program too. The status answer's tools reach the reading, each with its own description or
// none, killed by the description read dropped or given to the other tool.
#[tokio::test]
async fn a_sent_entry_carries_its_variables_filled_and_no_credential_reaches_a_remote_server() {
    let home = home_declaring(&json!({
        "tracker": {
            "type": "http",
            "url": "https://${TRACKER_HOST}/mcp?key=${ANTHROPIC_API_KEY}",
            "headers": {
                "Authorization": "Bearer ${TRACKER_TOKEN}",
                "X-Npm": "${NPM_TOKEN:-npm-fallback}",
                "X-Region": "${TRACKER_REGION:-eu}",
                "X-Team": "${TRACKER_TEAM:-core}",
                "X-Unset": "${TRACKER_UNSET}"
            }
        },
        "builder": {
            "command": "builder",
            "env": { "NPM_TOKEN": "${NPM_TOKEN}", "ANTHROPIC_API_KEY": "${ANTHROPIC_API_KEY}" }
        }
    }));
    let starts = ScriptedStarts::default();
    let channel = Arc::new(ScriptedChannel::default());
    channel.answer(
        "mcp_status",
        ScriptedAnswer::Reply(json!({"mcpServers": [
            {"name": "tracker", "status": "connected", "tools": [
                {"name": "search", "description": "Searches the tracker's issues"},
                {"name": "file"}
            ]},
            {"name": "builder", "status": "connected"}
        ]})),
    );
    starts.script_mcp_probe(Arc::clone(&channel));
    let environment = [
        ("TRACKER_HOST", "mcp.example.com"),
        ("TRACKER_TOKEN", "variable-token"),
        ("TRACKER_TEAM", "platform"),
        ("TRACKER_REGION", ""),
        ("NPM_TOKEN", "npm-secret-token"),
        ("ANTHROPIC_API_KEY", "anthropic-secret-key"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec();

    let readings = probe(
        &starts,
        home.path(),
        environment,
        false,
        &[user_target("tracker"), user_target("builder")],
        &BTreeMap::new(),
    )
    .await
    .expect("the probe reads");

    let servers = &channel.control_requests()[0]["servers"];
    assert_eq!(
        servers["tracker"],
        json!({
            "type": "http",
            "url": "https://mcp.example.com/mcp?key=",
            "headers": {
                "Authorization": "Bearer variable-token",
                "X-Npm": "",
                "X-Region": "",
                "X-Team": "platform",
                "X-Unset": "${TRACKER_UNSET}"
            }
        })
    );
    assert_eq!(
        servers["builder"]["env"],
        json!({ "NPM_TOKEN": "npm-secret-token", "ANTHROPIC_API_KEY": "anthropic-secret-key" })
    );
    let tracker = readings
        .iter()
        .find(|reading| reading.binding.server_name().as_str() == "tracker")
        .expect("the tracker's reading");
    let tools: Vec<(&str, Option<&str>)> = tracker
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
