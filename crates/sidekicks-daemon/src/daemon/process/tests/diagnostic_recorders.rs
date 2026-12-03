use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint};
use sidekicks_contracts::daemon::config::{DaemonConfigUpdate, DaemonConfigUpdateRequest};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::CAN_BIND_A_SOCKET_LISTENER;
use sidekicks_provider::port::tool_traces::ToolTrace;
use tokio_util::sync::CancellationToken;

use super::TestHome;
use crate::daemon::process::DaemonProcess;
use crate::daemon::process::stop::DaemonStopReason;
use crate::observability::diagnostic_buckets::recorders::{
    provider_messages_folder, tool_traces_folder,
};

// One line as a provider wrote it, its spacing kept, which a recorder must not normalize.
const SCRIPTED_LINE: &str = r#"{"type":"result", "spaced" : 1}"#;

// Each line of every day file in `folder`, parsed, oldest file first; none where the folder was
// never made.
fn recorded_lines(folder: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .map(|entry| entry.expect("the folder lists").path())
        .collect();
    files.sort();
    files
        .iter()
        .flat_map(|file| {
            fs::read_to_string(file)
                .expect("the day file reads")
                .lines()
                .map(|line| serde_json::from_str(line).expect("a line is JSON"))
                .collect::<Vec<Value>>()
        })
        .collect()
}

// The daemon started on `home`, and a client connected to it.
async fn start_with_client(home: &TestHome) -> (DaemonProcess, DaemonConnection) {
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    let client = DaemonConnection::connect(DaemonEndpoint::new(home.run_folder.clone()))
        .await
        .expect("the client connects");
    (process, client)
}

async fn set_switch(client: &DaemonConnection, setting: DaemonConfigUpdateRequest) {
    client
        .client()
        .call::<DaemonConfigUpdate>(&setting)
        .await
        .expect("the switch is set");
}

fn provider() -> ProviderId {
    ProviderId::new("claude".to_owned()).expect("the id is a provider id")
}

// A trace of the call `tool_call_id`, its arguments and result spaced as a provider wrote them.
fn trace(tool_call_id: &str) -> ToolTrace {
    ToolTrace {
        session_id: SessionId::new("7d3f8a52-2c1e-4f6b-9a0d-5e8b1c4d2f3a")
            .expect("the id is a UUID"),
        provider: provider(),
        tool_call_id: tool_call_id.to_owned(),
        tool_name: "Bash".to_owned(),
        arguments: RawValue::from_string(r#"{ "command" : "ls" }"#.to_owned())
            .expect("the arguments are JSON"),
        result: RawValue::from_string(SCRIPTED_LINE.to_owned()).expect("the result is JSON"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_diagnostic_switch_records_only_while_its_own_setting_is_on() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let (process, client) = start_with_client(&home).await;
    let ports = &process
        .providers
        .as_ref()
        .expect("the start keeps the providers")
        .ports;
    let raw_messages = ports
        .raw_provider_messages
        .port()
        .map(Arc::clone)
        .expect("the start registers the raw-message recorder");
    let tool_traces = ports
        .tool_traces
        .port()
        .map(Arc::clone)
        .expect("the start registers the tool-trace recorder");

    raw_messages
        .record(provider(), "while off".to_owned())
        .await;
    tool_traces.record(trace("while-off")).await;

    set_switch(&client, DaemonConfigUpdateRequest::RecordTraces(true)).await;
    tool_traces.record(trace("while-on")).await;
    raw_messages
        .record(provider(), "traces only".to_owned())
        .await;
    set_switch(&client, DaemonConfigUpdateRequest::RecordTraces(false)).await;

    set_switch(
        &client,
        DaemonConfigUpdateRequest::RecordProviderMessages(true),
    )
    .await;
    raw_messages
        .record(provider(), SCRIPTED_LINE.to_owned())
        .await;
    tool_traces.record(trace("messages-only")).await;
    set_switch(
        &client,
        DaemonConfigUpdateRequest::RecordProviderMessages(false),
    )
    .await;
    raw_messages
        .record(provider(), "off again".to_owned())
        .await;

    client.close().await;
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");

    let messages = recorded_lines(&provider_messages_folder(&home.data_folder()));
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0]["message"], SCRIPTED_LINE);
    let traces = recorded_lines(&tool_traces_folder(&home.data_folder()));
    assert_eq!(traces.len(), 1, "{traces:?}");
    assert_eq!(traces[0]["toolCallId"], "while-on");
    assert_eq!(traces[0]["arguments"], json!({ "command": "ls" }));
    assert_eq!(
        traces[0]["result"],
        json!({ "type": "result", "spaced": 1 })
    );
}
