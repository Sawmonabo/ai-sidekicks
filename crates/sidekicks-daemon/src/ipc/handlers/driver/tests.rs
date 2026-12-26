//! Provider account isolation and command-list admission over a test session.

use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::methods::{
    ProviderCommandListRequest, ProviderModelListRequest,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::capabilities::{
    DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
};
use sidekicks_provider::driver::contract::params_and_results::{ListModelsParams, ListModesParams};
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::registry_of_first_providers;
use sidekicks_session::run::engine::test_fixture::insert_run;
use sidekicks_session::run::live_bindings::LIVE_RUN_BINDINGS_STATEMENT_CAPACITY;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;

use super::{DriverMethodSources, list_models, list_modes, list_provider_commands};
use crate::daemon::schema::schema_parts;
use crate::orchestration::session_directory::SessionDirectory;

/// The statements the driver methods prepare beside the live bindings': the session's row and its
/// lead.
const READ_STATEMENT_CAPACITY: usize = 2;

/// The instant the tests' events carry.
const AT: &str = "2026-10-19T12:00:00.000Z";

/// A session the daemon holds and the sources the driver methods read through.
struct Fixture {
    database: TestDatabase,
    sources: DriverMethodSources,
    session_id: SessionId,
}

#[tokio::test]
async fn only_the_sessions_own_provider_reads_its_account_and_model() {
    let reads: Arc<Mutex<Vec<(usize, ListModelsParams)>>> = Arc::default();
    let mode_reads: Arc<Mutex<Vec<(usize, ListModesParams)>>> = Arc::default();
    let drivers = (0..2)
        .map(|index| {
            let reads = Arc::clone(&reads);
            let mode_reads = Arc::clone(&mode_reads);
            let mut driver = MockProviderDriver::new();
            driver
                .expect_list_modes()
                .times(1)
                .returning(move |params| {
                    mode_reads
                        .lock()
                        .expect("the reads are not poisoned")
                        .push((index, params));
                    async { Ok(Vec::new()) }.boxed()
                });
            driver
                .expect_list_models()
                .times(1)
                .returning(move |params| {
                    reads
                        .lock()
                        .expect("the reads are not poisoned")
                        .push((index, params));
                    async { Ok(Vec::new()) }.boxed()
                });
            driver
        })
        .collect();
    let fixture = fixture(drivers);
    let account = ProviderAccountId::new("account-1".to_owned()).expect("an account id");
    fixture
        .database
        .reader()
        .execute(
            "INSERT INTO session_events
               (id, session_id, sequence, occurred_at, monotonic_ns, category, type, payload)
             VALUES (?1, ?2, 0, ?3, 0, 'sessionLifecycle', 'session.created', ?4)",
            params![
                mint_uuid_v7().to_string(),
                fixture.session_id.text().as_str(),
                AT,
                json!({
                    "mainAgent": {
                        "agentId": mint_uuid_v7().to_string(),
                        "binding": {
                            "providerName": STAND_IN_PROVIDERS[1].id,
                            "modelId": "model-1",
                            "effort": null,
                            "providerAccountId": account,
                        },
                    },
                })
                .to_string(),
            ],
        )
        .expect("the test creates the session's lead");

    list_models(
        &fixture.sources,
        ProviderModelListRequest::Catalog {
            session_id: Some(fixture.session_id),
        },
    )
    .await
    .expect("the list answers");

    let mut reads = reads.lock().expect("the reads are not poisoned").clone();
    reads.sort_by_key(|(index, _)| *index);
    assert_eq!(
        reads,
        [
            (
                0,
                ListModelsParams {
                    independent_agent: None,
                    session_id: Some(fixture.session_id),
                    provider_account_id: None,
                }
            ),
            (
                1,
                ListModelsParams {
                    independent_agent: None,
                    session_id: Some(fixture.session_id),
                    provider_account_id: Some(account.clone()),
                }
            ),
        ]
    );

    list_modes(&fixture.sources, fixture.session_id)
        .await
        .expect("the list answers");

    let mut mode_reads = mode_reads
        .lock()
        .expect("the reads are not poisoned")
        .clone();
    mode_reads.sort_by_key(|(index, _)| *index);
    assert_eq!(
        mode_reads,
        [
            (
                0,
                ListModesParams {
                    session_id: None,
                    provider_account_id: None,
                    model: None,
                }
            ),
            (
                1,
                ListModesParams {
                    session_id: Some(fixture.session_id),
                    provider_account_id: Some(account),
                    model: Some(ProviderToken::new("model-1".to_owned()).expect("a model")),
                }
            ),
        ]
    );
}

#[tokio::test]
async fn every_binding_is_admitted_before_any_command_list_is_read() {
    let mut first = MockProviderDriver::new();
    first.expect_list_provider_commands().times(0);
    let mut second = MockProviderDriver::new();
    second.expect_list_provider_commands().times(0);
    let fixture = fixture(vec![first, second]);
    let agent_id = AgentId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is an agent id");
    for index in 0..2 {
        live_run_of_agent(&fixture, &agent_id, index);
    }
    for (index, offers_commands) in [(0, true), (1, false)] {
        fixture
            .sources
            .providers
            .record_capabilities(
                &STAND_IN_PROVIDERS[index].provider_id(),
                DriverCapabilities {
                    flags: DriverCapabilityFlags::from_fn(|flag| {
                        offers_commands && flag == DriverCapabilityFlag::ProviderCommands
                    }),
                    contract_version: FreeFormText::new("1".to_owned()).expect("valid text"),
                },
            )
            .expect("the provider is registered");
    }

    let listed = list_provider_commands(
        &fixture.sources,
        ProviderCommandListRequest {
            session_id: fixture.session_id,
            agent_id,
        },
    )
    .await;

    let Err(HandlerError::Refused(refusal)) = listed else {
        panic!("the second binding is refused, got {listed:?}");
    };
    assert_eq!(refusal.code, RefusalCode::ProviderCapabilityUnsupported);
}

fn fixture(drivers: Vec<MockProviderDriver>) -> Fixture {
    let database = TestDatabase::new(schema_parts());
    let schema = database.opener()().expect("the test creates its database");
    let session_id = test_session_id();
    insert_session_row(&schema, session_id.text().as_str(), None, None);
    let drivers = drivers
        .into_iter()
        .map(|mut driver| {
            driver.expect_request_pricer().returning(|| None);
            Arc::new(driver) as Arc<dyn ProviderDriver>
        })
        .collect();
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        READ_STATEMENT_CAPACITY + LIVE_RUN_BINDINGS_STATEMENT_CAPACITY,
    ));
    let providers = Arc::new(registry_of_first_providers(drivers));
    let read_damaged_from_sequence: Arc<DamagedFromSequenceReader> = Arc::new(|_: &SessionId| None);
    let sources = DriverMethodSources {
        directory: Arc::new(SessionDirectory {
            pool: Arc::clone(&pool),
            providers: Arc::clone(&providers),
            read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        }),
        pool,
        providers,
        read_damaged_from_sequence,
        price_list: Arc::new(PortRegistration::new("price list")),
    };
    Fixture {
        database,
        sources,
        session_id,
    }
}

// Writes a live run of `agent_id`, queued for it, bound to the stand-in provider at `index`.
fn live_run_of_agent(fixture: &Fixture, agent_id: &AgentId, index: usize) {
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&fixture.database, fixture.session_id, run_id, "running");
    let connection = fixture.database.reader();
    connection
        .execute(
            "INSERT INTO session_events
               (id, session_id, sequence, occurred_at, monotonic_ns, category, type, payload,
                run_id)
             VALUES (?1, ?2, ?3, ?4, 0, 'runLifecycle', 'agent.run.queued', ?5, ?6)",
            params![
                mint_uuid_v7().to_string(),
                fixture.session_id.text().as_str(),
                i64::try_from(index).expect("a small index"),
                AT,
                json!({ "agentId": agent_id }).to_string(),
                run_id.text().as_str(),
            ],
        )
        .expect("the test queues the run");
    connection
        .execute(
            "INSERT INTO runtime_bindings (id, run_id, provider_name, contract_version,
               cli_version_raw, spawn_config, created_at, updated_at)
             VALUES (?1, ?2, ?3, '1.0.0', '1.0.0', ?4, '', '')",
            params![
                format!("binding-{index}"),
                run_id.text().as_str(),
                STAND_IN_PROVIDERS[index].id,
                json!({
                    "providerAccountId": "account-1",
                    "resolvedExecutablePath": "/bin/provider"
                })
                .to_string(),
            ],
        )
        .expect("the test binds the run");
}
