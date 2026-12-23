//! A session's metered spend and its resting copies', recorded through the usage sink and priced
//! as it is recorded, and the models a session moves to marked in use.

use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::usage_turns::sightings::{
    is_sighting_passed_over, mark_sighting_statements, open_sighting_record_statement,
    read_sighting_passed_over, sessionless_sighting_statements,
};
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::ports::{
    HeldRequest, RequestHeldListener, SessionlessOutcome, SessionlessRequest,
};
use sidekicks_provider::driver::test_registry::TestProviderAccounts;
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountReader};
use sidekicks_provider::port::usage_sink::{
    MeteredUsage, PricedRequest, ProviderQuotaWindow, RecordedUsage, UsageSink,
};
use sidekicks_provider::pricing::test_fixture::started_list;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use tempfile::TempDir;
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use super::super::intake::USAGE_RECORDER_QUEUE;
use super::{LiveCodexSession, TEST_TURN};
use crate::service::supervisor::test_service::ScriptedCodexService;
use crate::session::inbound::CodexSessionInbound;
use crate::session::test_fixture::TEST_THREAD;
use crate::telemetry::exported_response::CodexExportedResponse;
use crate::telemetry::rollouts::file::CodexRolloutFile;

/// A usage record that records nothing until its gate opens, then records each delta in arrival
/// order as a row of its own, its sighting first decided by the usage record's own statements on a
/// store test database, so a sighting passed over records no row; it counts each delta it was
/// handed and each it decided, and keeps each row recorded, each priced request, each request
/// handed to the repricing and each request no session owns handed to it whose sighting the
/// repricing's own statements, on the same database, find not passed over.
pub(crate) struct GatedUsage {
    gate: watch::Receiver<bool>,
    handed: AtomicUsize,
    decided: AtomicUsize,
    sightings: OnceCell<SightingRecord>,
    pub(crate) metered: Mutex<Vec<MeteredUsage>>,
    pub(crate) costs: Mutex<Vec<PricedRequest>>,
    pub(crate) held: Mutex<Vec<HeldRequest>>,
    pub(crate) sessionless: Mutex<Vec<SessionlessRequest>>,
}

// The usage record's table of sightings on a store test database of its own, beside the test's
// account, and its writer.
struct SightingRecord {
    writer: DatabaseWriter,
    database: TestDatabase,
}

// More reports than the recorder's queue holds, metered while the sink is stalled, are each
// recorded once the sink moves, in metering order. Killed by a full queue that drops a batch, and
// by recording the batches out of order.
#[tokio::test]
async fn a_stalled_sink_loses_no_metered_spend_and_records_it_in_order() {
    let mut live = LiveCodexSession::start(&[]).await;
    tokio::time::pause();
    let (open, gate) = watch::channel(false);
    let usage = Arc::new(GatedUsage::new(gate));
    assert!(
        live.driver
            .ports
            .usage
            .register(Arc::clone(&usage) as _)
            .is_ok()
    );
    // Report k carries k tokens more than the one before.
    let reports = u64::try_from(USAGE_RECORDER_QUEUE).expect("the queue's size fits") + 8;
    let mut total = 0;
    for report in 1..=reports {
        total += report;
        live.scripted.script.send(&token_usage_frame(
            TEST_THREAD,
            &json!({"inputTokens": total, "outputTokens": 0, "totalTokens": total}),
            &json!({"inputTokens": report, "outputTokens": 0, "totalTokens": report}),
        ));
    }
    answer_region_read(&mut live.scripted).await;
    // The paused clock moves only once every task waits, so the session's task has metered every
    // report it can, past the queue's room, and waits on the full queue.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let handed_while_stalled = usage.handed.load(Ordering::Relaxed);
    open.send_replace(true);

    let expected: Vec<Option<u64>> = (1..=reports).map(Some).collect();
    poll_until(
        || usage.input_deltas(),
        |deltas| deltas.len() >= expected.len(),
    )
    .await;
    // The sink held the first delta alone while stalled.
    assert_eq!(handed_while_stalled, 1);
    assert_eq!(usage.input_deltas(), expected);
}

// A turn's two billed searches, a page it opened and the first search stated again on the stream,
// then its rollout file naming the second search again, a search only the file names and a page
// it opened: on an API key each billed search is charged once at OpenAI's published $0.01, since
// the model's row carries no per-search rate, and on a plan each is part of the plan, leaving no
// event, row or sighting, though a token row after them and a search once the account reads as a
// key both land. Killed by no charge (no cost), by an opened page or a repeat charged (more than
// three), by the file's search left uncharged (two), by holding a row with no search rate
// (nothing priced), by charging a plan's searches and by recording them at no charge (a plan's
// searches handed to the record).
#[rstest]
#[case::api_key(ProviderAuthMode::ApiKey)]
#[case::plan(ProviderAuthMode::OauthSubscription)]
#[tokio::test]
async fn each_billed_search_is_charged_once_on_a_key_and_never_on_a_plan(
    #[case] sign_in_kind: ProviderAuthMode,
) {
    let mut live = LiveCodexSession::start(&[]).await;
    let usage = Arc::new(GatedUsage::new(watch::channel(true).1));
    let accounts = Arc::new(TestProviderAccounts::new(
        CurrentProviderAccount::NoneRegistered,
    ));
    accounts.set_sign_in_kind(Some(sign_in_kind));
    let scratch = TempDir::new().expect("a scratch folder");
    let stop = CancellationToken::new();
    let (price_list, _server) = started_list(
        &scratch.path().join("price-list"),
        r#"W/"gpt-5""#,
        br#"{"m1": {"input_cost_per_token": 3e-06},
            "seed-only": {"input_cost_per_token": 2e-06},
            "gpt-5": {"input_cost_per_token": 1.25e-06, "output_cost_per_token": 1e-05}}"#,
        &stop,
    )
    .await;
    let ports = &live.driver.ports;
    assert!(ports.usage.register(Arc::clone(&usage) as _).is_ok());
    assert!(ports.request_held.register(Arc::clone(&usage) as _).is_ok());
    assert!(ports.price_list.register(price_list).is_ok());
    assert!(
        ports
            .provider_accounts
            .register(Arc::clone(&accounts) as Arc<dyn ProviderAccountReader>)
            .is_ok()
    );

    for (search_id, action) in [
        ("ws_1", "search"),
        ("ws_2", "openPage"),
        ("ws_3", "search"),
        ("ws_1", "search"),
    ] {
        live.scripted
            .script
            .send(&web_search_frame(search_id, action));
    }
    let is_plan = sign_in_kind == ProviderAuthMode::OauthSubscription;
    // A plan's searches record nothing, so no region is read for them.
    if !is_plan {
        answer_region_read(&mut live.scripted).await;
    }
    let at = "2026-11-14T10:00:00.000Z";
    let mut file = CodexRolloutFile::default();
    let hand_over: Vec<CodexExportedResponse> = [
        json!({"timestamp": at, "type": "session_meta", "payload": {"id": TEST_THREAD}}),
        json!({"timestamp": at, "type": "turn_context",
            "payload": {"turn_id": TEST_TURN, "model": "gpt-5"}}),
        json!({"timestamp": at, "type": "event_msg", "payload": {
            "type": "thread_settings_applied", "thread_id": TEST_THREAD, "thread_settings": {}}}),
        rollout_search_line(at, "ws_3", "search"),
        rollout_search_line(at, "ws_4", "search"),
        rollout_search_line(at, "ws_5", "open_page"),
    ]
    .iter()
    .filter_map(|line| file.read_line(line.to_string().as_bytes(), 0))
    .filter_map(|request| {
        let provider_account_id = live.scripted.service.account_at(request.at_ms);
        CodexExportedResponse::from_rollout(TEST_THREAD, request, None, provider_account_id)
    })
    .collect();
    assert!(
        live.scripted
            .service
            .push_session_item(
                &live.session_id,
                CodexSessionInbound::ExportedResponses(hand_over)
            )
            .is_ok()
    );

    let (charged, expected) = if is_plan {
        // The recorder takes the session's spend in order, so a token row after the searches lands
        // only once each was decided; then a search on the account, now a key's, lands.
        let counts = json!({"inputTokens": 1_000, "outputTokens": 100, "totalTokens": 1_100});
        live.scripted
            .script
            .send(&token_usage_frame(TEST_THREAD, &counts, &counts));
        answer_region_read(&mut live.scripted).await;
        assert_eq!(usage.rows_once_decided(1).await.len(), 1);
        accounts.set_sign_in_kind(Some(ProviderAuthMode::ApiKey));
        live.scripted
            .script
            .send(&web_search_frame("ws_6", "search"));
        assert_eq!(usage.rows_once_decided(2).await.len(), 2);
        (vec![None, Some(1)], vec![2_250, 10_000])
    } else {
        // The opened pages are no row; each repeat is decided and passed over.
        assert_eq!(usage.rows_once_decided(5).await.len(), 3);
        (vec![Some(1); 3], vec![10_000; 3])
    };
    poll_until(
        || {
            lock(&usage.costs)
                .iter()
                .map(|request| request.rows.len())
                .sum::<usize>()
        },
        |priced| *priced >= expected.len(),
    )
    .await;
    stop.cancel();
    if is_plan {
        // No search of the plan's reached the record: no event, row or sighting was written.
        assert_eq!(usage.handed.load(Ordering::Relaxed), 2);
    }
    let rows: Vec<Option<u64>> = lock(&usage.metered)
        .iter()
        .map(|metered| metered.delta.request.web_search_requests)
        .collect();
    assert_eq!(rows, charged);
    let shares: Vec<u64> = lock(&usage.costs)
        .iter()
        .flat_map(|request| request.rows.iter().map(|row| row.cost_usd_micros.0.get()))
        .collect();
    assert_eq!(shares, expected);
    assert!(lock(&usage.held).is_empty());
}

impl GatedUsage {
    /// A record whose gate `gate` opens.
    pub(crate) fn new(gate: watch::Receiver<bool>) -> Self {
        Self {
            gate,
            handed: AtomicUsize::new(0),
            decided: AtomicUsize::new(0),
            sightings: OnceCell::new(),
            metered: Mutex::default(),
            costs: Mutex::default(),
            held: Mutex::default(),
            sessionless: Mutex::default(),
        }
    }

    /// The input and output of each row recorded, in order, once `decided` deltas were decided.
    pub(crate) async fn rows_once_decided(
        &self,
        decided: usize,
    ) -> Vec<(Option<u64>, Option<u64>)> {
        poll_until(
            || self.decided.load(Ordering::Relaxed),
            |count| *count >= decided,
        )
        .await;
        lock(&self.metered)
            .iter()
            .map(|metered| {
                (
                    metered.delta.axis_deltas.input,
                    metered.delta.axis_deltas.output,
                )
            })
            .collect()
    }

    // Whether `metered`'s sighting is its request's first, decided as the usage record decides it:
    // read first, then its record opened, or the mark written where the read passes it over, read
    // again where the write refuses what the read said; a delta with no sighting is recorded.
    async fn is_first_sighting(&self, metered: &MeteredUsage) -> bool {
        let Some(sighting) = &metered.delta.sighting else {
            return true;
        };
        let record = self.sightings.get_or_init(SightingRecord::open).await;
        let account = metered
            .provider_account_id
            .clone()
            .unwrap_or_else(test_provider_account_id);
        loop {
            let is_passed_over = read_sighting_passed_over(&record.database.reader(), sighting)
                .expect("the sighting reads");
            if is_passed_over {
                let marked = record
                    .writer
                    .write(Vec::from(mark_sighting_statements(
                        sighting,
                        None,
                        None,
                        metered.delta.billing_turn.as_ref(),
                    )))
                    .await
                    .expect("the sighting's mark writes");
                if is_sighting_passed_over(&marked) {
                    return false;
                }
                continue;
            }
            let opened = record
                .writer
                .write(vec![open_sighting_record_statement(
                    sighting,
                    metered.session_id,
                    &account,
                )])
                .await;
            match opened {
                Ok(_results) => return true,
                Err(error) => assert_eq!(
                    error.refused_statement_index(),
                    Some(0),
                    "only the record refuses a sighting"
                ),
            }
        }
    }

    // The input delta of each row recorded, in order.
    fn input_deltas(&self) -> Vec<Option<u64>> {
        lock(&self.metered)
            .iter()
            .map(|metered| metered.delta.axis_deltas.input)
            .collect()
    }
}

impl SightingRecord {
    async fn open() -> Self {
        let database = TestDatabase::new(sidekicks_store::database::schema::schema_parts());
        let writer = DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database");
        database
            .reader()
            .execute(
                "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                   billing_mode, created_at, updated_at)
                 VALUES (?1, 'codex', '/homes/test', 'subscription', ?2, ?2)",
                [
                    test_provider_account_id().as_str(),
                    "2026-01-01T00:00:00.000Z",
                ],
            )
            .expect("the test's account is registered");
        Self { writer, database }
    }
}

impl UsageSink for GatedUsage {
    fn record_metered(
        &self,
        metered: MeteredUsage,
    ) -> BoxFuture<'_, Result<Option<RecordedUsage>, Box<dyn Error + Send + Sync>>> {
        async move {
            let row = self.handed.fetch_add(1, Ordering::Relaxed);
            let mut gate = self.gate.clone();
            gate.wait_for(|is_open| *is_open)
                .await
                .expect("the test holds the gate open");
            if !self.is_first_sighting(&metered).await {
                self.decided.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            lock(&self.metered).push(metered);
            self.decided.fetch_add(1, Ordering::Relaxed);
            Ok(Some(RecordedUsage {
                event_id: FreeFormText::new(format!("event-{row}")).expect("an event id"),
                run_id: None,
                provider_account_id: test_provider_account_id(),
                subagent_id: None,
            }))
        }
        .boxed()
    }

    fn record_cost(
        &self,
        request: PricedRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.costs).push(request);
        async { Ok(()) }.boxed()
    }

    fn record_quota_windows(
        &self,
        _provider: ProviderId,
        _provider_account_id: ProviderAccountId,
        _windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Ok(()) }.boxed()
    }

    fn record_whole_quota_windows(
        &self,
        _provider: ProviderId,
        _provider_account_id: ProviderAccountId,
        _windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Ok(()) }.boxed()
    }

    fn read_prior_emitted(
        &self,
        _session_id: SessionId,
        _thread_id: String,
    ) -> BoxFuture<'_, Result<UsageAxisCounts, Box<dyn Error + Send + Sync>>> {
        async { Ok(UsageAxisCounts::default()) }.boxed()
    }

    fn read_thread_speed_at(
        &self,
        _session_id: SessionId,
        _at: sidekicks_contracts::wire::instant::WireInstant,
    ) -> BoxFuture<'_, Result<Option<String>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }

    fn read_run_at(
        &self,
        _session_id: SessionId,
        _at: sidekicks_contracts::wire::instant::WireInstant,
    ) -> BoxFuture<
        '_,
        Result<Option<sidekicks_contracts::run::id::RunId>, Box<dyn Error + Send + Sync>>,
    > {
        async { Ok(None) }.boxed()
    }
}

impl RequestHeldListener for GatedUsage {
    fn record_sessionless_cost(
        &self,
        _row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
        _cost: UsdMicros,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        unreachable!("the fixture does not start a turn price worker")
    }

    fn request_held(
        &self,
        held: HeldRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.held).push(held);
        async { Ok(()) }.boxed()
    }

    fn sessionless_requests_held(
        &self,
        requests: Vec<SessionlessRequest>,
    ) -> BoxFuture<'_, Result<Vec<SessionlessOutcome>, Box<dyn Error + Send + Sync>>> {
        async move {
            let record = self.sightings.get_or_init(SightingRecord::open).await;
            let mut outcomes = Vec::with_capacity(requests.len());
            for request in requests {
                if let Some(sighting) = &request.sighting {
                    let statements = sessionless_sighting_statements(
                        sighting,
                        &request.provider_account_id,
                        &request.spend,
                        sidekicks_provider::account::usage_turns::mint_sessionless_turn_id()
                            .as_str(),
                        request.billing_turn.as_ref(),
                    );
                    let written = record
                        .writer
                        .write(Vec::from(statements))
                        .await
                        .expect("the sighting's statements write");
                    if written.first().is_none_or(|opened| opened.row_count == 0) {
                        outcomes.push(SessionlessOutcome::PassedOver);
                        continue;
                    }
                }
                lock(&self.sessionless).push(request);
                outcomes.push(SessionlessOutcome::Written);
            }
            Ok(outcomes)
        }
        .boxed()
    }
}

/// A `thread/tokenUsage/updated` frame on `thread_id` and the test's turn with the conversation's
/// `total` and the last request's `last`.
pub(crate) fn token_usage_frame(thread_id: &str, total: &Value, last: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": thread_id,
            "turnId": TEST_TURN,
            "tokenUsage": { "total": total, "last": last, "modelContextWindow": 258_400 },
        },
    })
}

/// Answers the recorder's region read on `scripted` with no base URL set: the API's own host, no
/// region.
pub(crate) async fn answer_region_read(scripted: &mut ScriptedCodexService) {
    let request = scripted.next_request("config/read").await;
    scripted
        .script
        .answer(&request, &json!({ "config": {}, "origins": {} }));
}

/// An `item/completed` frame on the session's thread and the test's turn completing the
/// `webSearch` item `search_id` whose action is `action`.
fn web_search_frame(search_id: &str, action: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "item": {
                "type": "webSearch", "id": search_id, "query": "steer order",
                "action": {"type": action, "query": "steer order"},
            },
        },
    })
}

/// A `response_item` line of the session's thread's rollout file on the test's turn: the
/// `web_search_call` item `search_id` whose action is `action`.
fn rollout_search_line(at: &str, search_id: &str, action: &str) -> Value {
    json!({
        "timestamp": at,
        "type": "response_item",
        "payload": {
            "type": "web_search_call", "id": search_id, "status": "completed",
            "action": {"type": action, "query": "steer order"},
            "internal_chat_message_metadata_passthrough": {"turn_id": TEST_TURN},
        },
    })
}
