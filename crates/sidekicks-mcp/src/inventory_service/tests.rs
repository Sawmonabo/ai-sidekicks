use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, ready};
use rusqlite::params;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::{
    McpAnsweredInventoryEntry, McpServerIdempotencyClass, McpServerInventoryEntry, McpToolOverride,
    McpToolReading, McpToolSetting,
};
use sidekicks_contracts::mcp::server::requests::McpServerListRequest;
use sidekicks_contracts::mcp::server::{
    McpApprovalMode, McpServerBindingRef, McpServerName, McpServerStatus, McpToolDescription,
    McpToolName,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::mcp_server::read::{
    McpProbeReading, McpProbeScope, McpServerDeclaration, McpServerPolicy, McpServerToolDefaults,
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::{McpListedTool, McpServerReading};
use sidekicks_provider::driver::test_registry::registry_of_first_providers;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use tokio::sync::oneshot;

use super::{McpInventoryService, tool_readings};
use crate::schema::schema_parts;
use crate::status::machine_probe::McpMachineProbeGate;
use crate::status::notices::McpNoticeBoard;
use crate::test_inventory::open_test_inventory;

/// The statements a read connection keeps prepared: the store's, the accounts' and the roots'.
const READ_STATEMENT_CAPACITY: usize = 8;

/// How long a wait the test expects to end lasts before the test fails instead of hanging.
const WAIT_BOUND: Duration = Duration::from_secs(10);

const REFRESH: McpServerListRequest = McpServerListRequest {
    refresh: Some(true),
};

/// The description the probe lists for the `search` tool; it lists none for `delete`.
const SEARCH_DESCRIPTION: &str = "Searches the docs by keyword";

/// What a test's driver answers a read with, given the registry's provider and the request.
type DriverAnswer = Box<
    dyn FnMut(
            ProviderId,
            McpServersReadRequest,
        ) -> BoxFuture<'static, Result<ProviderMcpServersReading, DriverError>>
        + Send,
>;

/// An inventory over one provider whose driver answers through a test's closure, with the real
/// store, tracker, gate and attribution table, and the binding `docs`'s row stored.
struct TestInventory {
    /// Held so the database file outlives the inventory reading it.
    _database: TestDatabase,
    provider: ProviderId,
    service: Arc<McpInventoryService>,
    gate: Arc<McpMachineProbeGate>,
    /// The probe scope of each read the driver was asked, in order.
    probes: Arc<Mutex<Vec<McpProbeScope>>>,
}

/// Two refreshes of one provider start one probe: the second waits for the first's and reads
/// what it recorded, so both answer the probe's reading, each tool with the description the probe
/// listed for it or none. Killed by the gate dropped, which sends a second probe and never leaves
/// the second refresh waiting, and by a description dropped or given to the other tool.
#[tokio::test]
async fn two_refreshes_of_one_provider_start_one_probe_and_both_answer_its_reading() {
    let (release, released) = oneshot::channel::<()>();
    let released = Mutex::new(Some(released));
    let inventory = open_inventory(Box::new(move |provider, request| {
        // The first read the driver is asked holds until the test lets it go.
        let hold = lock(&released).take();
        async move {
            if let Some(hold) = hold {
                hold.await.expect("the test lets the probe go");
            }
            Ok(reading_of(&provider, &request))
        }
        .boxed()
    }))
    .await;
    let let_the_probe_go = async {
        tokio::time::timeout(WAIT_BOUND, async {
            while inventory.gate.waiting_reads(&inventory.provider) != Some(1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the second refresh waits for the running probe");
        release.send(()).expect("the probe is held");
    };

    let (first, second, ()) = tokio::join!(
        inventory.service.list(&REFRESH),
        inventory.service.list(&REFRESH),
        let_the_probe_go
    );

    assert_eq!(
        *lock(&inventory.probes),
        [McpProbeScope::EveryBinding, McpProbeScope::None]
    );
    for entries in [first, second] {
        let (status, tools) =
            docs_entry(entries.expect("the inventory lists on a refresh").servers);
        assert_eq!(status, McpServerStatus::Connected);
        assert_eq!(
            tools,
            [
                server_tool("search", Some(SEARCH_DESCRIPTION)),
                server_tool("delete", None)
            ]
        );
    }
}

/// An override keeps a missing tool's settings without presenting it as listed.
#[test]
fn an_override_only_tool_reads_no_description() {
    let overrides = [McpToolOverride {
        tool_name: tool("archive"),
        enabled: Some(false),
        approval_mode: None,
        idempotency_class: None,
    }];

    let readings = tool_readings(
        &[listed("search", Some(SEARCH_DESCRIPTION))],
        &McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
        &overrides,
    );

    let archive = readings
        .iter()
        .find(|reading| reading.tool_name.as_str() == "archive")
        .expect("the override-only tool reads");
    assert!(!archive.is_listed);
    assert_eq!(archive.description, None);
}

async fn open_inventory(answer: DriverAnswer) -> TestInventory {
    open_inventory_over(vec![answer]).await
}

/// An inventory over the table's first providers, one answering through each of `answers`, the
/// first provider's `docs` row stored.
async fn open_inventory_over(answers: Vec<DriverAnswer>) -> TestInventory {
    let database = TestDatabase::new(schema_parts());
    let writer = Arc::new(
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database"),
    );
    let reads = Arc::new(DatabaseReadPool::new(
        database.path(),
        READ_STATEMENT_CAPACITY,
    ));
    let probes = Arc::new(Mutex::new(Vec::new()));
    let mut providers_of_registry = Vec::new();
    let mut drivers: Vec<Arc<dyn ProviderDriver>> = Vec::new();
    for mut answer in answers {
        let provider_of_registry: Arc<OnceLock<ProviderId>> = Arc::new(OnceLock::new());
        let mut driver = MockProviderDriver::new();
        driver.expect_project_mcp_servers().returning(|| None);
        let provider_of_driver = Arc::clone(&provider_of_registry);
        let driver_probes = Arc::clone(&probes);
        driver.expect_read_mcp_servers().returning(move |request| {
            let provider = provider_of_driver
                .get()
                .expect("the registry names the provider")
                .clone();
            lock(&driver_probes).push(request.probe.clone());
            answer(provider, request)
        });
        driver
            .expect_reread_live_mcp_statuses()
            .returning(|| ready(()).boxed());
        providers_of_registry.push(provider_of_registry);
        drivers.push(Arc::new(driver));
    }
    let providers = Arc::new(registry_of_first_providers(drivers));
    for ((provider, _driver), provider_of_registry) in
        providers.drivers().zip(&providers_of_registry)
    {
        provider_of_registry
            .set(provider.clone())
            .expect("the provider is named once");
    }
    let (provider, _driver) = providers.drivers().next().expect("a provider");
    let provider = provider.clone();
    database
        .reader()
        .execute(
            "INSERT INTO mcp_server_bindings
               (provider, scope, server_name, first_observed_at, updated_at)
             VALUES (?1, 'user', 'docs', 't', 't')",
            params![provider.as_str()],
        )
        .expect("the binding's row is stored");
    let inventory = open_test_inventory(
        providers,
        writer,
        reads,
        Arc::new(McpNoticeBoard::default()),
    )
    .await;
    TestInventory {
        _database: database,
        provider,
        service: inventory.service,
        gate: inventory.probe_gate,
        probes,
    }
}

fn tool(name: &str) -> McpToolName {
    McpToolName::new(name.to_owned()).expect("a tool name")
}

fn tool_description(text: &str) -> McpToolDescription {
    McpToolDescription::new(text.to_owned()).expect("a tool description")
}

/// A tool as its server lists it, with `description` where it gives one.
fn listed(name: &str, description: Option<&str>) -> McpListedTool {
    McpListedTool {
        annotations: Default::default(),
        name: tool(name),
        title: None,
        description: description.map(tool_description),
    }
}

fn docs_binding(provider: &ProviderId) -> McpServerBindingRef {
    McpServerBindingRef::User {
        provider: provider.clone(),
        server_name: McpServerName::new("docs".to_owned()).expect("a server name"),
    }
}

/// The driver's reading: one `user` server, which the probe, where the request asks for one,
/// reads connected with two tools, the first described and the second not.
fn reading_of(provider: &ProviderId, request: &McpServersReadRequest) -> ProviderMcpServersReading {
    let binding = docs_binding(provider);
    let probe_readings = if request.probe == McpProbeScope::EveryBinding {
        vec![McpProbeReading {
            binding: binding.clone(),
            managed_account: None,
            reading: McpServerReading::Observed(McpServerStatus::Connected),
            failure_text: None,
            tools: vec![
                listed("search", Some(SEARCH_DESCRIPTION)),
                listed("delete", None),
            ],
        }]
    } else {
        Vec::new()
    };
    ProviderMcpServersReading {
        declarations: vec![McpServerDeclaration {
            binding,
            config: McpServerConfigView::Stdio {
                command: "docs-server".to_owned(),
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
            is_switch_kept_by_daemon: true,
            tool_defaults: McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
            organization_managed: None,
            plugin_verdict: None,
        }],
        roots: Vec::new(),
        session_configs: Vec::new(),
        is_machine_managed: false,
        server_policy: McpServerPolicy::default(),
        account_servers: Vec::new(),
        probe_readings,
        failed_roots: Vec::new(),
        failed_accounts: Vec::new(),
        refused_config_files: Vec::new(),
    }
}

/// The one entry of a list, as the answered `user` entry's status and tools.
fn docs_entry(entries: Vec<McpServerInventoryEntry>) -> (McpServerStatus, Vec<McpToolReading>) {
    let [entry] = <[_; 1]>::try_from(entries).expect("one entry");
    answered_status_and_tools(entry)
}

fn answered_status_and_tools(
    entry: McpServerInventoryEntry,
) -> (McpServerStatus, Vec<McpToolReading>) {
    let McpServerInventoryEntry::Answered(McpAnsweredInventoryEntry::User {
        status, tools, ..
    }) = entry
    else {
        panic!("the user binding's answered entry: {entry:?}");
    };
    (status, tools)
}

/// A tool the server offers with `description` where it gives one, every facet the server's own.
fn server_tool(tool_name: &str, description: Option<&str>) -> McpToolReading {
    McpToolReading {
        tool_name: tool(tool_name),
        tool_word: sidekicks_provider::tool_call_action::tool_word(tool_name),
        title: None,
        is_listed: true,
        description: description.map(tool_description),
        enabled: McpToolSetting::Server { value: true },
        approval_mode: McpToolSetting::Server {
            value: McpApprovalMode::Auto,
        },
        idempotency_class: McpToolSetting::Server {
            value: McpServerIdempotencyClass::Value,
        },
    }
}
