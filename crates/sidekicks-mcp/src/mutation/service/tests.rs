use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::{BoxFuture, ready};
use rusqlite::{OptionalExtension as _, params};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::event::McpSubscribeEmission;
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::mcp::server::requests::{
    McpServerDeleteRequest, McpServerEnabledUpdateRequest, McpServerUpsertRequest,
};
use sidekicks_contracts::mcp::server::{
    McpApplicationGrade, McpApprovalMode, McpServerBindingRef, McpServerConfigChangedNotice,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::feed::{CreditGate, Feed};
use sidekicks_platforms::CredentialStore as PlatformCredentialStore;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{McpServerAddressReading, NoPersonServerEntry};
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::mcp_server::read::{
    McpServerDeclaration, McpServerPolicy, McpServerToolDefaults, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::write::{
    McpConfigSelection, McpServerEntry, McpServerObserved, McpServerObservedEntry, McpServerWrite,
    McpServerWriteOutcome,
};
use sidekicks_provider::driver::test_registry::{first_provider, registry_of_first_providers};
use sidekicks_provider::tool_server_name::{DAEMON_TOOL_SERVER_NAME, McpServerNameRefusal};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::credential_store::test_keychain::test_keychain;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::{McpMutationService, McpMutationSources, McpRemoval, McpRemovalRows, McpRemovalRules};
use crate::mutation::receipts::tests::{idempotency_key, receipts_over_a_database};
use crate::mutation::settle::tests::settled;
use crate::status::notices::McpNoticeBoard;
use crate::test_inventory::open_test_inventory;

/// The trigger that refuses every receipt's commit, so a write lands and its receipt stays
/// `pending`.
const FAIL_COMMITS_SQL: &str = "CREATE TRIGGER fail_commits BEFORE UPDATE ON mcp_mutation_receipts
     BEGIN SELECT RAISE(ABORT, 'the test fails this commit'); END";

/// What every server a scripted config declares is.
pub(crate) enum ScriptedServer {
    /// A program the provider starts.
    Program,
    /// A server reached over streamable HTTP at `url`, whose address read answers `address`, or
    /// `Unreadable` where it is `None`, while the server is declared and no entry after, and whose
    /// every write first awaits `before_write`.
    Remote {
        /// The stripped address the declaration carries.
        url: String,
        /// The whole address its read answers.
        address: Option<McpServerAddress>,
        /// What each write awaits before it is applied.
        before_write: WriteHook,
    },
}

/// What a scripted write awaits before it is applied.
pub(crate) type WriteHook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// A mutation service over a fresh database and keychain, the first stand-in providers answered by
/// a test's drivers in order, with the real inventory, binding store and receipts under it, and a
/// feed reading the board its tracker and the service send on.
pub(super) struct Fixture {
    database: TestDatabase,
    pub(super) service: McpMutationService,
    notices: Box<dyn Feed<Emission = McpSubscribeEmission>>,
    _data_folder: TempDir,
    _platform_store: PlatformCredentialStore,
}

/// A driver over a config holding the `user` servers `declared`, each declared as `server` is,
/// each write of which is answered `outcome` and is expected `writes` times; a write that is not
/// refused adds or removes its server, which the next observe and read then see, an added `local`
/// server as the off user entry a provider that emulates `local` writes. Each declaration says the
/// daemon keeps its switch where `is_switch_kept_by_daemon` is set.
pub(crate) fn scripted_driver(
    provider: &ProviderId,
    declared: &[&str],
    outcome: McpServerWriteOutcome,
    writes: usize,
    is_switch_kept_by_daemon: bool,
    server: ScriptedServer,
) -> MockProviderDriver {
    // Each declared server by name, with its entry's own switch.
    let config: Arc<Mutex<HashMap<String, Option<bool>>>> = Arc::new(Mutex::new(
        declared
            .iter()
            .map(|name| ((*name).to_owned(), None))
            .collect(),
    ));
    let mut driver = MockProviderDriver::new();
    driver.expect_project_mcp_servers().returning(|| None);
    driver
        .expect_reread_live_mcp_statuses()
        .returning(|| Box::pin(ready(())));
    let server = Arc::new(server);
    expect_declarations_read(
        &mut driver,
        provider,
        Arc::clone(&config),
        is_switch_kept_by_daemon,
        Arc::clone(&server),
    );
    let observe_config = Arc::clone(&config);
    driver
        .expect_observe_mcp_server()
        .returning(move |binding| {
            let is_present = lock(&observe_config).contains_key(binding.server_name().as_str());
            Box::pin(ready(Ok(McpServerObserved {
                unconfirmed_reload: None,
                selection: Some(McpConfigSelection::Binding),
                entry: if is_present {
                    McpServerObservedEntry::Present(entry())
                } else {
                    McpServerObservedEntry::Absent
                },
                config_version: None,
                config_files: Vec::new(),
            })))
        });
    let (address_config, address_server) = (Arc::clone(&config), Arc::clone(&server));
    driver
        .expect_read_mcp_server_addresses()
        .returning(move |requests| {
            let config = lock(&address_config);
            let readings = requests
                .into_iter()
                .map(|request| {
                    let is_present = config.contains_key(request.binding.server_name().as_str());
                    match (&*address_server, is_present) {
                        (ScriptedServer::Remote { address, .. }, true) => {
                            Ok(address.clone().map_or(
                                McpServerAddressReading::Unreadable,
                                McpServerAddressReading::Declared,
                            ))
                        }
                        (ScriptedServer::Remote { .. } | ScriptedServer::Program, _) => Err(
                            DriverError::NoPersonServerEntry(Box::new(NoPersonServerEntry {
                                binding: request.binding,
                            })),
                        ),
                    }
                })
                .collect();
            Box::pin(ready(readings))
        });
    driver
        .expect_compose_mcp_server()
        .returning(|_binding, _config, _before| Ok(entry()));
    driver
        .expect_write_mcp_server()
        .times(writes)
        .returning(move |write, _before| {
            let before_write = match &*server {
                ScriptedServer::Remote { before_write, .. } => before_write(),
                ScriptedServer::Program => Box::pin(ready(())),
            };
            let config = Arc::clone(&config);
            let outcome = outcome.clone();
            Box::pin(async move {
                before_write.await;
                apply_write(&config, &write, &outcome);
                outcome
            })
        });
    driver
}

/// A removal of the `user` server `name` under `key`.
pub(crate) fn delete(
    provider: &ProviderId,
    key: &ClientUuid,
    name: &str,
) -> McpServerDeleteRequest {
    let mut request = user_binding(provider, name);
    request["clientIdempotencyKey"] = json!(key.as_str());
    serde_json::from_value(request).expect("a delete request")
}

impl Fixture {
    pub(super) async fn new(
        drivers: Vec<Arc<dyn ProviderDriver>>,
        removal_rows: Option<McpRemovalRows>,
    ) -> Self {
        let (database, _receipts, writer, reads) = receipts_over_a_database().await;
        let (data_folder, platform_store, keychain) = test_keychain(KeychainService::McpReceiptKey);
        let providers = Arc::new(registry_of_first_providers(drivers));
        let board = Arc::new(McpNoticeBoard::default());
        let notices = board.follow().await.expect("the board's follow succeeds");
        let inventory = open_test_inventory(
            Arc::clone(&providers),
            Arc::clone(&writer),
            Arc::clone(&reads),
            Arc::clone(&board),
        )
        .await;
        let service = McpMutationService::new(McpMutationSources {
            providers,
            inventory: inventory.service,
            keychain,
            writer,
            reads,
            removal_rows,
            board,
        });
        Self {
            database,
            service,
            notices: Box::new(notices),
            _data_folder: data_folder,
            _platform_store: platform_store,
        }
    }

    /// `key`'s receipt status, `None` where it has no receipt.
    pub(super) fn receipt_status(&self, key: &ClientUuid) -> Option<String> {
        self.database
            .reader()
            .query_row(
                "SELECT status FROM mcp_mutation_receipts WHERE client_idempotency_key = ?1",
                params![key.as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("the test reads the receipt")
    }

    pub(super) fn count(&self, sql: &str) -> i64 {
        self.database
            .reader()
            .query_row(sql, [], |row| row.get(0))
            .expect("the test counts the rows")
    }

    pub(super) fn run(&self, sql: &str) {
        self.database
            .reader()
            .execute_batch(sql)
            .expect("the test changes the database");
    }

    /// The config-changed notices waiting on the fixture's feed, in the order it reads them; the
    /// tracker's status notices are passed over.
    pub(super) fn config_notices(&mut self) -> Vec<McpServerConfigChangedNotice> {
        let gate = CreditGate::with_credit(1);
        let mut notices = Vec::new();
        while let Some(read) = self.notices.next(&gate).now_or_never() {
            let Some(emission) = read.expect("the board never fails") else {
                break;
            };
            match emission {
                McpSubscribeEmission::ConfigChanged(notice) => notices.push(notice),
                McpSubscribeEmission::StatusChanged(_)
                | McpSubscribeEmission::GovernanceEvent(_) => {}
            }
        }
        notices
    }
}

/// The `user` server `name`'s binding.
pub(super) fn user_binding_ref(provider: &ProviderId, name: &str) -> McpServerBindingRef {
    serde_json::from_value(user_binding(provider, name)).expect("a binding")
}

/// A write that lands while its receipt's commit is refused leaves the receipt `pending`, writes
/// no binding row and sends no notice; the start's pass then commits it once, as landed, with its
/// row, one config-changed notice and no second write, and the retry's saved answer sends none.
/// Killed by a commit apart from the binding's row, by a pass that skips the receipt, by a notice
/// sent before the commit, and by no notice at a settle.
#[tokio::test]
async fn a_landed_write_whose_commit_failed_is_committed_by_the_start() {
    let provider = first_provider();
    let driver = scripted_driver(
        &provider,
        &[],
        McpServerWriteOutcome::Applied {
            reload_failure: None,
        },
        1,
        false,
        ScriptedServer::Program,
    );
    let mut fixture = Fixture::new(vec![Arc::new(driver)], None).await;
    let key = idempotency_key();
    fixture.run(FAIL_COMMITS_SQL);

    let answer = fixture
        .service
        .upsert(
            upsert(&provider, &key, "docs", "npx"),
            CancellationToken::new(),
        )
        .await;

    assert_eq!(code(&answer), Some(RefusalCode::McpBindingStoreUnavailable));
    assert_eq!(fixture.receipt_status(&key).as_deref(), Some("pending"));
    assert_eq!(fixture.count("SELECT count(*) FROM mcp_server_bindings"), 0);
    assert_eq!(fixture.config_notices(), Vec::new());

    fixture.run("DROP TRIGGER fail_commits");
    fixture.service.settle_pending();
    settled(&fixture.service.pending).await;

    assert_eq!(fixture.receipt_status(&key).as_deref(), Some("committed"));
    assert_eq!(fixture.count("SELECT count(*) FROM mcp_server_bindings"), 1);
    let settled_bindings: Vec<_> = fixture
        .config_notices()
        .iter()
        .map(McpServerConfigChangedNotice::binding)
        .collect();
    assert_eq!(settled_bindings, vec![user_binding_ref(&provider, "docs")]);
    let retry = fixture
        .service
        .upsert(
            upsert(&provider, &key, "docs", "npx"),
            CancellationToken::new(),
        )
        .await
        .expect("the retry answers the settled change");
    assert_eq!(retry.applied, McpApplicationGrade::UserConfigWrite);
    assert_eq!(fixture.config_notices(), Vec::new());
}

/// A change the preflight refuses writes no receipt and reaches no driver call past the
/// declarations read, whose driver answers that read alone with nothing declared: the upsert for
/// the name the registered provider's rule keeps for the daemon, the removal and the switch for a
/// binding it does not declare; a connector's switch, which the daemon keeps per project, is
/// refused before its commit. Killed by the receipt begun or the daemon-kept switch committed
/// before the check, and by the observe, the compose or the write moved ahead of it.
#[tokio::test]
async fn a_change_the_preflight_refuses_writes_no_receipt() {
    let provider = first_provider();
    let mut driver = MockProviderDriver::new();
    driver.expect_project_mcp_servers().returning(|| None);
    expect_declarations_read(
        &mut driver,
        &provider,
        Arc::default(),
        false,
        Arc::new(ScriptedServer::Program),
    );
    let fixture = Fixture::new(vec![Arc::new(driver)], None).await;

    let upserted = fixture
        .service
        .upsert(
            upsert(
                &provider,
                &idempotency_key(),
                DAEMON_TOOL_SERVER_NAME,
                "npx",
            ),
            CancellationToken::new(),
        )
        .await;
    let deleted = fixture
        .service
        .delete(
            delete(&provider, &idempotency_key(), "docs"),
            CancellationToken::new(),
        )
        .await;
    let switched = fixture
        .service
        .set_enabled(
            switch_off(&provider, &idempotency_key(), "docs"),
            CancellationToken::new(),
        )
        .await;
    let connector_switch = json!({
        "scope": "connector",
        "provider": provider.as_str(),
        "scopeRef": "account-1",
        "serverName": "slack",
        "clientIdempotencyKey": idempotency_key().as_str(),
        "enabled": false,
        "projectRoot": "/work/app",
    });
    let connector_switched = fixture
        .service
        .set_enabled(
            serde_json::from_value(connector_switch).expect("a switch request"),
            CancellationToken::new(),
        )
        .await;

    assert_eq!(code(&upserted), Some(RefusalCode::McpServerConfigInvalid));
    assert_eq!(
        refusal(&upserted).map(|error| error.message.clone()),
        Some(format!(
            "the MCP server configuration is invalid: {}",
            McpServerNameRefusal::KeptByDaemon
        ))
    );
    for answer in [code(&deleted), code(&switched), code(&connector_switched)] {
        assert_eq!(answer, Some(RefusalCode::McpServerNotFound));
    }
    assert_eq!(
        fixture.count("SELECT count(*) FROM mcp_mutation_receipts"),
        0
    );
}

/// A removal whose commit failed after the write is settled by the start's pass with the removal
/// port's rows in the receipt's own write, as the live removal writes them. Killed by the settler
/// committing without the port's rows.
#[tokio::test]
async fn a_removal_settled_at_the_start_commits_the_ports_rows() {
    let provider = first_provider();
    let driver = scripted_driver(
        &provider,
        &["docs"],
        McpServerWriteOutcome::Applied {
            reload_failure: None,
        },
        1,
        false,
        ScriptedServer::Program,
    );
    struct Marker;
    impl McpRemovalRules for Marker {
        fn prepare<'a>(
            &'a self,
            _binding: McpServerBindingRef,
            _driver: &'a dyn ProviderDriver,
        ) -> BoxFuture<'a, Result<McpRemoval<'a>, DomainError>> {
            let mut removal = McpRemoval::default();
            removal.rows.push(WriteStatement {
                sql: "INSERT INTO mcp_server_bindings (provider, scope, server_name,
                    first_observed_at, updated_at)
                  VALUES ('provider-a', 'user', 'marker', 't', 't')"
                    .into(),
                bindings: StatementBindings::None,
                expected_row_count: Some(1),
            });
            ready(Ok(removal)).boxed()
        }
    }
    let fixture = Fixture::new(vec![Arc::new(driver)], Some(Arc::new(Marker))).await;
    let key = idempotency_key();
    let markers = "SELECT count(*) FROM mcp_server_bindings WHERE server_name = 'marker'";
    fixture.run(FAIL_COMMITS_SQL);

    let answer = fixture
        .service
        .delete(delete(&provider, &key, "docs"), CancellationToken::new())
        .await;

    assert_eq!(code(&answer), Some(RefusalCode::McpBindingStoreUnavailable));
    assert_eq!(fixture.count(markers), 0);

    fixture.run("DROP TRIGGER fail_commits");
    fixture.service.settle_pending();
    settled(&fixture.service.pending).await;

    assert_eq!(fixture.receipt_status(&key).as_deref(), Some("committed"));
    assert_eq!(fixture.count(markers), 1);
}

/// The one entry every server's declaration holds in the scripted config.
fn entry() -> McpServerEntry {
    McpServerEntry::from_members(
        serde_json::from_value(json!({ "command": "npx" })).expect("the entry is an object"),
    )
}

/// A switch-off of the `user` server `name` under `key`.
fn switch_off(
    provider: &ProviderId,
    key: &ClientUuid,
    name: &str,
) -> McpServerEnabledUpdateRequest {
    let mut request = user_binding(provider, name);
    request["clientIdempotencyKey"] = json!(key.as_str());
    request["enabled"] = json!(false);
    serde_json::from_value(request).expect("a switch request")
}

fn refusal<Response>(answer: &Result<Response, HandlerError>) -> Option<&DomainError> {
    match answer {
        Err(HandlerError::Refused(error)) => Some(error),
        Ok(_) | Err(HandlerError::Internal(_) | HandlerError::Canceled) => None,
    }
}

/// The refusal code of a change or command.
pub(super) fn code<Response>(answer: &Result<Response, HandlerError>) -> Option<RefusalCode> {
    refusal(answer).map(|error| error.code)
}

/// Answers `driver`'s every declarations read with the `user` servers `config` holds, each
/// declared as `server` with its own switch, kept by the daemon where `is_switch_kept_by_daemon` is
/// set.
fn expect_declarations_read(
    driver: &mut MockProviderDriver,
    provider: &ProviderId,
    config: Arc<Mutex<HashMap<String, Option<bool>>>>,
    is_switch_kept_by_daemon: bool,
    server: Arc<ScriptedServer>,
) {
    let provider = provider.clone();
    driver.expect_read_mcp_servers().returning(move |_request| {
        let declarations = lock(&config)
            .iter()
            .map(|(name, enabled)| {
                declaration(&provider, name, *enabled, is_switch_kept_by_daemon, &server)
            })
            .collect();
        Box::pin(ready(Ok(ProviderMcpServersReading {
            declarations,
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
}

// Applies `write` to `config` unless `outcome` refuses it.
fn apply_write(
    config: &Mutex<HashMap<String, Option<bool>>>,
    write: &McpServerWrite,
    outcome: &McpServerWriteOutcome,
) {
    if !matches!(outcome, McpServerWriteOutcome::Refused(_)) {
        let mut config = lock(config);
        match write {
            McpServerWrite::Upsert { binding, .. } => {
                let binding = binding.binding();
                let enabled = matches!(binding, McpServerBindingRef::Local { .. }).then_some(false);
                config.insert(binding.server_name().as_str().to_owned(), enabled);
            }
            McpServerWrite::Remove { binding } => {
                config.remove(binding.binding().server_name().as_str());
            }
            McpServerWrite::SetEnabled { binding, .. } => {
                config
                    .entry(binding.server_name().as_str().to_owned())
                    .or_insert(None);
            }
        }
    }
}

/// The `user` server `name`'s declaration as `server`, a program with the entry's command, with
/// its own switch `enabled`, its switch kept by the daemon where `is_switch_kept_by_daemon` is set.
fn declaration(
    provider: &ProviderId,
    name: &str,
    enabled: Option<bool>,
    is_switch_kept_by_daemon: bool,
    server: &ScriptedServer,
) -> McpServerDeclaration {
    let config = match server {
        ScriptedServer::Program => McpServerConfigView::Stdio {
            command: "npx".to_owned(),
            args: None,
            env_var_names: None,
            enabled,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
        ScriptedServer::Remote { url, .. } => McpServerConfigView::Http {
            url: url.clone(),
            url_query_param_names: None,
            header_names: None,
            bearer_token_env_var: None,
            env_http_headers: None,
            oauth_scopes: None,
            oauth_resource: None,
            enabled,
            required: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
        },
    };
    McpServerDeclaration {
        binding: serde_json::from_value(user_binding(provider, name)).expect("a binding"),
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
        is_switch_kept_by_daemon,
        tool_defaults: McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
        organization_managed: None,
        plugin_verdict: None,
    }
}

fn user_binding(provider: &ProviderId, name: &str) -> Value {
    json!({ "scope": "user", "provider": provider.as_str(), "serverName": name })
}

/// An upsert of the `user` server `name` under `key`, declaring `command`.
fn upsert(
    provider: &ProviderId,
    key: &ClientUuid,
    name: &str,
    command: &str,
) -> McpServerUpsertRequest {
    let mut request = user_binding(provider, name);
    request["clientIdempotencyKey"] = json!(key.as_str());
    request["config"] = json!({ "transport": "stdio", "command": command });
    serde_json::from_value(request).expect("an upsert request")
}
