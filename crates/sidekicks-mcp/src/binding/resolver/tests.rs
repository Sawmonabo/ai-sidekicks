//! Account and project declarations across overlapping reads.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpRootReading, McpServerDeclaration, McpServerPolicy,
    McpServerToolDefaults, McpSessionConfig, ProviderMcpServersReading,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::{McpAccountsAsked, McpAttributionTable};

fn root(path: &str) -> PlacedPath {
    PlacedPath {
        path: FilesystemPath::new(path.to_owned()).expect("a test path is a path"),
        place: None,
    }
}

fn server_name(name: &str) -> McpServerName {
    McpServerName::new(name.to_owned()).expect("a server name")
}

fn project_binding(provider: &ProviderId, root: &PlacedPath, name: &str) -> McpServerBindingRef {
    McpServerBindingRef::Project {
        provider: provider.clone(),
        scope_ref: root.path.clone(),
        place: None,
        server_name: server_name(name),
    }
}

fn declaration(binding: McpServerBindingRef) -> McpServerDeclaration {
    McpServerDeclaration {
        binding,
        config: McpServerConfigView::Stdio {
            command: "server".to_owned(),
            args: None,
            env_var_names: None,
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
        superseded_in: Vec::new(),
        kept_out_by: Vec::new(),
        account_sign_in: None,
        unreported_text: None,
        display_name: None,
        plugin_label: None,
        description: None,
        disabled_in: Vec::new(),
        is_read_only: false,
        sign_in_settings: None,
        is_switch_kept_by_daemon: false,
        tool_defaults: McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
        organization_managed: None,
        plugin_verdict: None,
    }
}

// A provider's reading of `declarations`, with each of `roots` loading its own `docs` project
// binding by the provider's own config.
fn reading(
    provider: &ProviderId,
    roots: &[PlacedPath],
    declarations: Vec<McpServerBindingRef>,
) -> ProviderMcpServersReading {
    ProviderMcpServersReading {
        declarations: declarations.into_iter().map(declaration).collect(),
        roots: roots
            .iter()
            .map(|root| McpRootReading {
                provider_loaded: vec![project_binding(provider, root, "docs")],
                root: root.clone(),
                kept_out_server_names: Vec::new(),
            })
            .collect(),
        session_configs: vec![McpSessionConfig {
            root: None,
            servers: Vec::new(),
        }],
        is_machine_managed: false,
        server_policy: McpServerPolicy::default(),
        account_servers: Vec::new(),
        probe_readings: Vec::new(),
        failed_roots: Vec::new(),
        failed_accounts: Vec::new(),
        refused_config_files: Vec::new(),
    }
}

/// A fill, which asks no account, stamped after a list and finishing first, leaves the list's
/// newly declared connector binding to take its place, while the fill's own bindings stand.
/// Killed by the list's replace skipped whole as stale, and by its accounts' bindings taken
/// over a later read that asked them.
#[test]
fn a_fill_finishing_before_an_older_list_keeps_the_lists_account_bindings() {
    let provider = ProviderId::new("provider-a".to_owned()).expect("a provider id");
    let root_a = root("/repos/a");
    let connector = |name: &str| McpServerBindingRef::Connector {
        provider: provider.clone(),
        scope_ref: test_provider_account_id(),
        server_name: server_name(name),
    };
    let user_docs = McpServerBindingRef::User {
        provider: provider.clone(),
        server_name: server_name("docs"),
    };
    let listing = |connector_name: &str| ProviderMcpServersReading {
        account_servers: vec![McpAccountServers {
            provider_account_id: test_provider_account_id(),
            root_loads: Default::default(),
            declarations: Some(vec![declaration(connector(connector_name))]),
        }],
        ..reading(&provider, std::slice::from_ref(&root_a), Vec::new())
    };
    let table = McpAttributionTable::default();
    let list_stamp = table.stamp_read();
    let fill_stamp = table.stamp_read();
    let fill = reading(
        &provider,
        std::slice::from_ref(&root_a),
        vec![user_docs.clone()],
    );

    assert!(table.replace_provider_loaded(
        &provider,
        None,
        &fill,
        McpAccountsAsked::NotAsked,
        fill_stamp
    ));
    assert!(!table.replace_provider_loaded(
        &provider,
        None,
        &listing("mail"),
        McpAccountsAsked::Asked,
        list_stamp
    ));

    let account_bindings = || {
        table
            .session_declarations(&provider, &test_provider_account_id(), None)
            .into_iter()
            .map(|(declaration, _)| declaration.binding)
            .collect::<Vec<_>>()
    };
    assert_eq!(account_bindings(), vec![connector("mail")]);
    assert_eq!(table.resolve(&provider, None, &server_name("mail")), None);
    assert_eq!(
        table.resolve(&provider, None, &server_name("docs")),
        Some(user_docs)
    );
    let newer_list_stamp = table.stamp_read();
    table.replace_provider_loaded(
        &provider,
        None,
        &listing("calendar"),
        McpAccountsAsked::Asked,
        newer_list_stamp,
    );
    assert!(!table.replace_provider_loaded(
        &provider,
        None,
        &listing("mail"),
        McpAccountsAsked::Asked,
        list_stamp
    ));
    assert_eq!(account_bindings(), vec![connector("calendar")]);
}
