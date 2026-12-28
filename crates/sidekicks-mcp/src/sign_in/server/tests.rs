use std::sync::{Arc, Mutex};

use futures::future::ready;
use rstest::rstest;
use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{EnvironmentRow, MachineSettings};
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    McpServerAddressReading, McpSignInEntry, McpSignInEntryReading,
};
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::mcp_server::read::{
    McpServerDeclaration, McpServerPolicy, McpServerSignInSettings, McpServerToolDefaults,
    ProviderMcpServersReading,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::test_registry::{
    first_provider, registered_test_accounts, registry_of_first_providers,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_workspace::machine_settings::FixedMachineSettings;
use sidekicks_workspace::project::records::ProjectRecords;
use sidekicks_workspace::project::test_doubles::{FoldersThere, NoSessions};
use sidekicks_workspace::test_rows::project_and_mount_rows;

use super::SignInTargetReads;
use crate::inventory_service::McpInventoryService;
use crate::mutation::receipts::tests::receipts_over_a_database;
use crate::status::notices::McpNoticeBoard;
use crate::test_inventory::open_test_inventory;

/// The whole address the test entry declares, its user name and query kept.
const DECLARED_ADDRESS: &str = "https://user@docs.example.test/mcp?key=k";

/// The project a test attaches at `/repos/app`, its id its mount's too.
const PROJECT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e81";

/// The real inventory over a test's drivers, with the database, writer, read pool and board
/// under it, which a sign-in's target and its receipts are read from.
pub(crate) struct TestSources {
    /// The registered providers, each answered by its test driver.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The inventory over them.
    pub(crate) inventory: Arc<McpInventoryService>,
    /// The writer the receipts and the binding store go through.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The read pool the receipts and the binding store are read on.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The board the inventory's tracker sends on.
    pub(crate) board: Arc<McpNoticeBoard>,
    /// The database under them, which a test stores rows in.
    pub(crate) database: TestDatabase,
}

impl TestSources {
    /// The target reads over these sources, the accounts answering the test account as every
    /// provider's current one and the machine's settings their defaults, with no rows.
    pub(crate) fn target_reads(&self) -> SignInTargetReads {
        self.target_reads_over(MachineSettings::default())
    }

    /// The target reads over these sources, as [`Self::target_reads`] reads them, the
    /// machine's settings answering `settings`.
    pub(crate) fn target_reads_over(&self, settings: MachineSettings) -> SignInTargetReads {
        SignInTargetReads::new(
            Arc::clone(&self.inventory),
            Arc::clone(&self.providers),
            registered_test_accounts(CurrentProviderAccount::Current(test_provider_account_id())),
            Arc::new(FixedMachineSettings(settings)),
            Arc::new(ProjectRecords::new(
                Arc::clone(&self.reads),
                Arc::new(NoSessions),
                Arc::new(FoldersThere),
            )),
        )
    }
}

/// Fresh sources whose registry holds the table's first providers, answered by `drivers` in
/// order.
pub(crate) async fn test_sources(drivers: Vec<Arc<dyn ProviderDriver>>) -> TestSources {
    let (database, _receipts, writer, reads) = receipts_over_a_database().await;
    let providers = Arc::new(registry_of_first_providers(drivers));
    let board = Arc::new(McpNoticeBoard::default());
    let inventory = open_test_inventory(
        Arc::clone(&providers),
        Arc::clone(&writer),
        Arc::clone(&reads),
        Arc::clone(&board),
    )
    .await;
    TestSources {
        providers,
        inventory: inventory.service,
        writer,
        reads,
        board,
        database,
    }
}

/// The first provider's `user` binding of the server `docs`.
pub(crate) fn docs_binding() -> McpServerBindingRef {
    McpServerBindingRef::User {
        provider: first_provider(),
        server_name: server_name("docs"),
    }
}

/// A declaration of `binding` reached over streamable HTTP at the stripped address `url`.
pub(crate) fn remote_declaration(binding: &McpServerBindingRef, url: &str) -> McpServerDeclaration {
    declaration(
        binding,
        McpServerConfigView::Http {
            url: url.to_owned(),
            url_query_param_names: None,
            header_names: None,
            bearer_token_env_var: None,
            env_http_headers: None,
            oauth_scopes: None,
            oauth_resource: None,
            enabled: None,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
    )
}

/// A driver whose every server read declares `declarations`.
pub(crate) fn driver_declaring(declarations: Vec<McpServerDeclaration>) -> MockProviderDriver {
    let mut driver = MockProviderDriver::new();
    driver.expect_project_mcp_servers().returning(|| None);
    driver.expect_read_mcp_servers().returning(move |_request| {
        Box::pin(ready(Ok(ProviderMcpServersReading {
            declarations: declarations.clone(),
            roots: Vec::new(),
            session_configs: Vec::new(),
            is_machine_managed: false,
            server_policy: McpServerPolicy::default(),
            account_servers: Vec::new(),
            probe_readings: Vec::new(),
            failed_roots: Vec::new(),
            failed_accounts: Vec::new(),
            refused_config_files: Vec::new(),
        })))
    });
    driver
}

/// Has `driver` answer one address read with `answer`.
pub(crate) fn answer_address_read(
    driver: &mut MockProviderDriver,
    answer: Result<McpServerAddressReading, DriverError>,
) {
    driver
        .expect_read_mcp_server_addresses()
        .times(1)
        .return_once(move |_requests| Box::pin(ready(vec![answer])));
}

/// A sign-in's entry reading at `address`, with no callback of the provider's own and no secret.
pub(crate) fn entry_reading(address: McpServerAddressReading) -> McpSignInEntryReading {
    McpSignInEntryReading::Selected(Box::new(McpSignInEntry {
        profile: sidekicks_contracts::canonical_json::digest_canonical_json(&json!(
            DECLARED_ADDRESS
        ))
        .expect("a digest"),
        address,
        callback: None,
        owner_client_secret: None,
    }))
}

// The address read the driver receives and the target both carry the `Every project` rows
// for a `project` and a `user` binding, and the rows of the project attached at the binding's
// root only for the `project` binding. Killed by the project's rows never read (`project`),
// by a project's rows read for a binding with no project (`user`), and by the `Every project`
// rows dropped from the read or the target (both).
#[rstest]
#[case::project(json!({ "scope": "project", "scopeRef": "/repos/app" }), true)]
#[case::user(json!({ "scope": "user" }), false)]
#[tokio::test]
async fn a_target_read_carries_its_bindings_environment_rows(
    #[case] mut binding: serde_json::Value,
    #[case] is_in_project: bool,
) {
    binding["provider"] = json!(first_provider().as_str());
    binding["serverName"] = json!("docs");
    let binding: McpServerBindingRef = serde_json::from_value(binding).expect("a binding");
    let every_project_rows = EnvironmentRow::test_rows(&[("API_HOST", "every.example.test")]);
    let project_rows = EnvironmentRow::test_rows(&[("API_HOST", "project.example.test")]);
    let mut driver = driver_declaring(vec![remote_declaration(
        &binding,
        "https://docs.example.test/",
    )]);
    let asked = Arc::new(Mutex::new(None));
    let asked_by_driver = Arc::clone(&asked);
    driver
        .expect_read_mcp_sign_in_entry()
        .times(1)
        .return_once(move |request, _selection| {
            *asked_by_driver.lock().expect("never poisoned") = Some(request);
            Box::pin(ready(Ok(entry_reading(declared(DECLARED_ADDRESS)))))
        });
    let sources = test_sources(vec![Arc::new(driver)]).await;
    let connection = sources.database.reader();
    for row in project_and_mount_rows(PROJECT_ID, None) {
        connection
            .execute_batch(&row)
            .expect("the project and its mount are stored");
    }
    connection
        .execute(
            "UPDATE projects SET environment_rows = ?1 WHERE id = ?2",
            params![
                serde_json::to_string(&project_rows).expect("the rows serialize"),
                PROJECT_ID
            ],
        )
        .expect("the project's rows are stored");

    let read = sources
        .target_reads_over(MachineSettings {
            environment_rows: every_project_rows.clone(),
            ..MachineSettings::default()
        })
        .read(
            &binding,
            crate::mutation::receipts::tests::idempotency_key(),
            None,
        )
        .await
        .expect("the target reads");

    let expected_project_rows = if is_in_project {
        project_rows
    } else {
        Vec::new()
    };
    let address_read = asked
        .lock()
        .expect("never poisoned")
        .take()
        .expect("the driver is asked for the address");
    assert_eq!(address_read.every_project_rows, every_project_rows);
    assert_eq!(address_read.project_rows, expected_project_rows);
    assert_eq!(read.target.every_project_rows, every_project_rows);
    assert_eq!(read.target.project_rows, expected_project_rows);
}

// A sign-in is refused not found first, a connector included, and then for a metadata address
// that is not `https:`, ahead of the WebSocket check, with its reason beside the binding's fields;
// a listed connector still reaches its own refusal. Killed by the connector check made before the
// lookup, by the metadata check made after the WebSocket one, and by the reason left out of the
// refusal's fields.
#[rstest]
#[case::unlisted_connector(connector_binding(), Vec::new(), RefusalCode::McpServerNotFound, None)]
#[case::listed_connector(
    connector_binding(),
    vec![remote_declaration(&connector_binding(), "https://docs.example.test/")],
    RefusalCode::McpServerSignInUnsupported,
    Some("notReachedAtAddress")
)]
#[case::websocket_with_an_http_metadata_address(
    docs_binding(),
    vec![websocket_declaration("http://auth.example.test/.well-known/oauth-authorization-server")],
    RefusalCode::McpServerSignInUnsupported,
    Some("metadataAddressNotHttps")
)]
#[tokio::test]
async fn a_sign_in_is_refused_not_found_first_then_for_a_metadata_address_not_https(
    #[case] binding: McpServerBindingRef,
    #[case] declarations: Vec<McpServerDeclaration>,
    #[case] code: RefusalCode,
    #[case] reason: Option<&'static str>,
) {
    let sources = test_sources(vec![Arc::new(driver_declaring(declarations))]).await;

    let Err(HandlerError::Refused(refusal)) = sources
        .target_reads()
        .read(
            &binding,
            crate::mutation::receipts::tests::idempotency_key(),
            None,
        )
        .await
    else {
        panic!("the sign-in is refused");
    };

    assert_eq!(refusal.code, code);
    let fields = refusal.detail.expect("the refusal names its binding");
    assert_eq!(fields.get("serverName"), Some(&json!("docs")));
    assert_eq!(
        fields.get("reason"),
        reason.map(|reason| json!(reason)).as_ref()
    );
}

fn declared(address: &str) -> McpServerAddressReading {
    McpServerAddressReading::Declared(McpServerAddress::new(address).expect("a server address"))
}

fn declaration(binding: &McpServerBindingRef, config: McpServerConfigView) -> McpServerDeclaration {
    McpServerDeclaration {
        binding: binding.clone(),
        config,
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
        is_switch_kept_by_daemon: true,
        tool_defaults: McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
        organization_managed: None,
        plugin_verdict: None,
    }
}

// The first provider's connector `docs` of the test account.
fn connector_binding() -> McpServerBindingRef {
    McpServerBindingRef::Connector {
        provider: first_provider(),
        scope_ref: test_provider_account_id(),
        server_name: server_name("docs"),
    }
}

// A declaration of the `user` binding `docs` reached over a WebSocket, whose sign-in settings
// name `metadata_address` for its authorization server's metadata.
fn websocket_declaration(metadata_address: &str) -> McpServerDeclaration {
    McpServerDeclaration {
        sign_in_settings: Some(McpServerSignInSettings {
            declared_endpoint: None,
            client_id: None,
            callback_url: None,
            authorization_server_metadata_url: Some(metadata_address.to_owned()),
            asks_offline_access_where_listed: false,
        }),
        ..declaration(
            &docs_binding(),
            McpServerConfigView::Ws {
                url: "wss://docs.example.test/".to_owned(),
                url_query_param_names: None,
                header_names: None,
            },
        )
    }
}

fn server_name(name: &str) -> McpServerName {
    McpServerName::new(name.to_owned()).expect("a server name")
}
