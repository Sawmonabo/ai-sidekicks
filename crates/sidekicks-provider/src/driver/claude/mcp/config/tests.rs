use std::fs;
use std::path::Path;

use super::{
    ClaudeMcpConfigSources, ClaudeMcpRoot, ClaudePersonConfigFiles, read_claude_mcp_config,
};
use crate::driver::mcp_server::read::McpServerSignInSettings;
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::place::PlacedPath;

// A root at `folder`, read in place.
fn attached_root(folder: &Path) -> ClaudeMcpRoot {
    ClaudeMcpRoot {
        root: PlacedPath {
            path: FilesystemPath::new(folder.to_string_lossy().into_owned())
                .expect("a scratch folder is a path the wire carries"),
            place: None,
        },
        folder: folder.to_path_buf(),
    }
}

fn write_json(file: &Path, value: &serde_json::Value) {
    fs::create_dir_all(file.parent().expect("a file sits in a folder"))
        .expect("the file's folder is made");
    fs::write(file, value.to_string()).expect("the file is written");
}

fn server_name(name: &str) -> McpServerName {
    McpServerName::new(name.to_owned()).expect("a server name")
}

// A WebSocket server lists with its address and names too, and a remote entry's `oauth` members
// read as its sign-in settings and its view's scopes. Killed by keeping any value: a header, a
// bearer token, a query, userinfo or an environment value in the declaration or in the reading's
// `Debug`, the transient address and the metadata address included; by a WebSocket server left
// out; and by any of `clientId`, `callbackPort`, `scopes` or `authServerMetadataUrl` dropped.
#[tokio::test]
async fn a_declaration_reads_names_only_and_no_value_reaches_debug() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path().join("home");
    write_json(
        &home.join(".claude.json"),
        &json!({ "mcpServers": {
            "remote": {
                "type": "http",
                "url": concat!(
                    "https://alice-userinfo:hunter2-password@Mcp.Example.com/mcp",
                    "?api_key=query-secret-value&team=a"
                ),
                "headers": {
                    "Authorization": "Bearer bearer-secret-token",
                    "X-Api-Key": "header-secret-value",
                },
                "oauth": {
                    "clientId": "owner-client",
                    "callbackPort": 8080,
                    "scopes": "read write",
                    "authServerMetadataUrl": "https://auth.example.test/meta?tenant=metadata-secret",
                },
            },
            "program": {
                "command": "server",
                "args": ["--port", "8080"],
                "env": { "API_TOKEN": "env-secret-value" },
            },
            "socket": {
                "type": "ws",
                "url": "wss://socket.example.com/mcp?ticket=socket-secret-value",
                "headers": { "X-Socket-Key": "socket-header-secret" },
            },
        } }),
    );

    let reading = read_claude_mcp_config(&ClaudeMcpConfigSources {
        person: &ClaudePersonConfigFiles::resolve(&[], &home).await,
        managed_settings_folder: None,
        plugin_home: &scratch.path().join("plugin-home"),
        roots: &[],
    })
    .await
    .expect("the config reads");

    let configs: Vec<&McpServerConfigView> = reading
        .user_servers
        .iter()
        .map(|server| &server.config)
        .collect();
    assert_eq!(
        configs,
        [
            &McpServerConfigView::Stdio {
                command: "server".to_owned(),
                args: Some(vec!["--port".to_owned(), "8080".to_owned()]),
                env_var_names: Some(vec!["API_TOKEN".to_owned()]),
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            },
            &McpServerConfigView::Http {
                url: "https://Mcp.Example.com/mcp".to_owned(),
                url_query_param_names: Some(vec!["api_key".to_owned(), "team".to_owned()]),
                header_names: Some(vec!["Authorization".to_owned(), "X-Api-Key".to_owned()]),
                bearer_token_env_var: None,
                env_http_headers: None,
                oauth_scopes: Some(vec!["read".to_owned(), "write".to_owned()]),
                oauth_resource: None,
                enabled: None,
                required: None,
                startup_timeout_sec: None,
                tool_timeout_sec: None,
            },
            &McpServerConfigView::Ws {
                url: "wss://socket.example.com/mcp".to_owned(),
                url_query_param_names: Some(vec!["ticket".to_owned()]),
                header_names: Some(vec!["X-Socket-Key".to_owned()]),
            },
        ]
    );
    let settings: Vec<Option<&McpServerSignInSettings>> = reading
        .user_servers
        .iter()
        .map(|server| server.sign_in_settings.as_ref())
        .collect();
    assert_eq!(
        settings,
        [
            None,
            Some(&McpServerSignInSettings {
                client_id: Some("owner-client".to_owned()),
                callback_url: Some("http://localhost:8080/callback".to_owned()),
                authorization_server_metadata_url: Some(
                    "https://auth.example.test/meta?tenant=metadata-secret".to_owned()
                ),
                asks_offline_access_where_listed: true,
            }),
            None,
        ]
    );
    let printed = format!("{reading:?}");
    for secret in [
        "metadata-secret",
        "alice-userinfo",
        "hunter2-password",
        "query-secret-value",
        "bearer-secret-token",
        "header-secret-value",
        "env-secret-value",
        "socket-secret-value",
        "socket-header-secret",
    ] {
        assert!(
            !printed.contains(secret),
            "{secret} reached the reading's Debug"
        );
    }
}
