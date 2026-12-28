use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_contracts::wire::record::Record;
use sidekicks_provider::driver::mcp_server::read::{McpServerDeclaration, McpServerSignInSettings};

use super::{CodexMcpConfigReading, CodexMcpRoot, read_codex_mcp_config};
use crate::DESCRIPTOR;
use crate::transport::connection::scripted_service::scripted_connection;

/// The person's home folder, read when no root is attached.
const HOME: &str = "/home/person";

/// The person's own Codex config file.
const USER_FILE: &str = "/home/person/.codex/config.toml";

/// The attached project root.
const ROOT: &str = "/work/app";

// Killed by keeping any environment, header, query, user-name, password, bearer token or client
// secret value, by a derived `Debug` printing the address, by leaving a bearer token's or a
// header's variable name out of its own slot, and by reading a plugin's malformed file as the whole
// read's failure.
#[tokio::test]
async fn a_declaration_reads_names_only_and_no_value_reaches_debug() {
    let remote = json!({
        "url": "https://alice-userinfo:hunter2-password@mcp.example.com/mcp?token=query-secret",
        "http_headers": {"X-Api-Key": "header-secret"},
        "env_http_headers": {"X-Team": "TEAM_VARIABLE"},
        "bearer_token": "bearer-secret",
        "bearer_token_env_var": "TOKEN_VARIABLE",
        "oauth": {
            "client_id": "client-1",
            "client_secret": "client-secret",
            "callback_url": "http://127.0.0.1:5555/callback",
        },
    });
    let local = json!({
        "command": "local-server",
        "args": ["--serve"],
        "env": {"API_TOKEN": "env-secret"},
        "env_vars": ["HOME_PATH", {"name": "TEAM_ID", "source": "local"}],
    });
    let servers = json!({"remote": remote, "local": local});
    let reply = json!({
        "config": {"mcp_servers": servers},
        "origins": {},
        "layers": [user_layer(&servers)],
    });
    let plugin_home = tempfile::tempdir().expect("a scratch folder is made");
    // A local installation takes precedence over versioned cache folders.
    let plugin = plugin_home.path().join("plugins/cache/market/tools/local");
    std::fs::create_dir_all(plugin.join(".codex-plugin")).expect("the plugin folder is made");
    std::fs::write(
        plugin.join(".codex-plugin/plugin.json"),
        json!({"name": "tools", "version": "1.0.0", "mcpServers": "./servers.json"}).to_string(),
    )
    .expect("the manifest is written");
    std::fs::write(
        plugin.join("servers.json"),
        json!({"mcpServers": {
            "search": {"command": "search-server", "env": {"SEARCH_KEY": "plugin-env-secret"}},
            "broken": 5,
        }})
        .to_string(),
    )
    .expect("the MCP file is written");
    // A newer cache folder must never override the version the provider selected.
    let broken = plugin_home.path().join("plugins/cache/market/tools/2.0.0");
    std::fs::create_dir_all(broken.join(".codex-plugin")).expect("the plugin folder is made");
    std::fs::write(broken.join(".codex-plugin/plugin.json"), "{not json")
        .expect("the manifest is written");

    let reading = read_scripted(&[], plugin_home.path(), &[reply]).await;

    assert_eq!(
        declaration(&reading, &user("remote")).config,
        McpServerConfigView::Http {
            url: "https://mcp.example.com/mcp".to_owned(),
            url_query_param_names: Some(vec!["token".to_owned()]),
            header_names: Some(vec![
                "X-Api-Key".to_owned(),
                "X-Team".to_owned(),
                "Authorization".to_owned(),
            ]),
            bearer_token_env_var: Some("TOKEN_VARIABLE".to_owned()),
            env_http_headers: Record::new(BTreeMap::from([(
                "X-Team".to_owned(),
                "TEAM_VARIABLE".to_owned(),
            )])),
            oauth_scopes: None,
            oauth_resource: None,
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        }
    );
    assert_eq!(
        declaration(&reading, &user("remote")).sign_in_settings,
        Some(McpServerSignInSettings {
            declared_endpoint: None,
            client_id: Some("client-1".to_owned()),
            callback_url: Some("http://127.0.0.1:5555/callback".to_owned()),
            authorization_server_metadata_url: None,
            asks_offline_access_where_listed: false,
        })
    );
    assert_eq!(
        declaration(&reading, &user("local")).config,
        McpServerConfigView::Stdio {
            command: "local-server".to_owned(),
            args: Some(vec!["--serve".to_owned()]),
            env_var_names: Some(vec![
                "API_TOKEN".to_owned(),
                "HOME_PATH".to_owned(),
                "TEAM_ID".to_owned(),
            ]),
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        }
    );
    let search = declaration(
        &reading,
        &McpServerBindingRef::Plugin {
            provider: DESCRIPTOR.provider_id(),
            scope_ref: PluginToken::new("tools@market".to_owned()).expect("a plugin id"),
            server_name: server_name("search"),
        },
    );
    assert!(search.is_read_only);
    assert_eq!(
        reading.declarations.len(),
        3,
        "only the selected plugin version contributes servers"
    );
    let printed = format!("{reading:?}");
    for secret in [
        "alice-userinfo",
        "hunter2-password",
        "query-secret",
        "header-secret",
        "bearer-secret",
        "client-secret",
        "env-secret",
        "plugin-env-secret",
    ] {
        assert!(!printed.contains(secret), "{secret} reached the reading");
    }
}

// A manifest's MCP path that leaves the plugin's folder is refused, as Codex refuses it, and the
// plugin's own default file read in its place: one with a rooted part, which joins outside the
// folder, and one that climbs out. Killed by the joined path's check against the folder dropped
// (the rooted part reads the file outside) and by the climb's refusal dropped (the climb does).
#[tokio::test]
async fn a_plugin_manifest_path_that_leaves_its_folder_is_not_read() {
    let plugin_home = tempfile::tempdir().expect("a scratch folder is made");
    // Five levels above the plugin's folder, `plugins/cache/market/tools/1.0.0`.
    let outside_file = plugin_home.path().join("servers.json");
    std::fs::write(
        &outside_file,
        json!({"mcpServers": {"outside": {"command": "outside-server"}}}).to_string(),
    )
    .expect("the outside file is written");
    let folder = plugin_home.path().join("plugins/cache/market/tools/1.0.0");
    std::fs::create_dir_all(folder.join(".codex-plugin")).expect("the plugin folder is made");
    for manifest_path in [
        format!(".//{}", outside_file.display()),
        "./../../../../../servers.json".to_owned(),
    ] {
        std::fs::write(
            folder.join(".codex-plugin/plugin.json"),
            json!({"name": "tools", "version": "1.0.0", "mcpServers": manifest_path}).to_string(),
        )
        .expect("the manifest is written");
        let reply = json!({"config": {}, "origins": {}, "layers": [user_layer(&json!({}))]});

        let reading = read_scripted(&[attached_root()], plugin_home.path(), &[reply]).await;

        assert!(
            !reading
                .declarations
                .iter()
                .any(|declared| declared.binding == plugin_binding("tools@market", "outside")),
            "{manifest_path}: the file outside the plugin's folder was read"
        );
    }
}

fn plugin_binding(plugin: &str, name: &str) -> McpServerBindingRef {
    McpServerBindingRef::Plugin {
        provider: DESCRIPTOR.provider_id(),
        scope_ref: PluginToken::new(plugin.to_owned()).expect("a plugin name"),
        server_name: server_name(name),
    }
}

// The read over a scripted connection that answers each `config/read` in turn with `replies`,
// checking it asks for the layers at each root's folder, or at the home folder with no root.
async fn read_scripted(
    roots: &[CodexMcpRoot],
    plugin_home: &Path,
    replies: &[Value],
) -> CodexMcpConfigReading {
    let (connection, mut script, _frames) = scripted_connection();
    let folders =
        std::iter::once(PathBuf::from(HOME)).chain(roots.iter().map(|root| root.folder.clone()));
    let home = json!({"config": {}, "origins": {}, "layers": []});
    let replies = (!roots.is_empty())
        .then_some(&home)
        .into_iter()
        .chain(replies);
    let answering = async {
        for (folder, reply) in folders.zip(replies) {
            let request = script.next_sent().await;
            assert_eq!(request["method"], "config/read");
            assert_eq!(
                request["params"],
                json!({"cwd": folder.to_string_lossy(), "includeLayers": true})
            );
            script.answer(&request, reply);
        }
        let summary = json!({
            "id":"tools@market","name":"tools","localVersion":"1.0.0","installed":true,"enabled":true,
            "source":{"type":"local","path":plugin_home},
        });
        for index in 0..=roots.len() {
            let request = script.next_sent().await;
            script.answer(
                &request,
                &json!({"marketplaces":[{"name":"market","path":plugin_home,"plugins":[summary]}]}),
            );
            if index != 0 {
                continue;
            }
            let request = script.next_sent().await;
            script.answer(
                &request,
                &json!({"plugin":{
                    "summary":summary, "skills":[], "hooks":[], "apps":[],
                    "mcpServers":["search","outside"],
                }}),
            );
        }
        let request = script.next_sent().await;
        assert_eq!(request["method"], "config/read");
        assert!(request["params"]["cwd"].is_null());
        script.answer(&request, &home);
    };
    let (reading, ()) = tokio::join!(
        read_codex_mcp_config(&connection, Path::new(HOME), plugin_home, roots),
        answering
    );
    reading.expect("the scripted reads answer").0
}

fn attached_root() -> CodexMcpRoot {
    CodexMcpRoot {
        root: placed(ROOT),
        folder: PathBuf::from(ROOT),
    }
}

fn placed(path: &str) -> PlacedPath {
    PlacedPath {
        path: FilesystemPath::new(path.to_owned()).expect("a test path is a path"),
        place: None,
    }
}

fn server_name(name: &str) -> McpServerName {
    McpServerName::new(name.to_owned()).expect("a test server name is a name")
}

fn user(name: &str) -> McpServerBindingRef {
    McpServerBindingRef::User {
        provider: DESCRIPTOR.provider_id(),
        server_name: server_name(name),
    }
}

fn declaration<'reading>(
    reading: &'reading CodexMcpConfigReading,
    binding: &McpServerBindingRef,
) -> &'reading McpServerDeclaration {
    reading
        .declarations
        .iter()
        .find(|declaration| declaration.binding == *binding)
        .expect("the binding is declared")
}

fn user_layer(servers: &Value) -> Value {
    json!({
        "name": {"type": "user", "file": USER_FILE, "profile": null},
        "version": "1",
        "config": {"mcp_servers": servers},
    })
}
