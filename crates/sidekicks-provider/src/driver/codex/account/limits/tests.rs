use std::error::Error;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::{
    BillingMode, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;

use crate::account::registry::{AccountAdmission, HealthObservation, open_test_registry};
use crate::driver::ProviderAccountFolders;
use crate::driver::codex::DESCRIPTOR;
use crate::driver::codex::account::CodexAccountLegs;
use crate::driver::codex::rate_limits::CodexRateLimitFiling;
use crate::driver::codex::service::home::{CodexHomeKind, CodexServiceHome};
use crate::driver::codex::service::registry::{CodexServiceRegistry, OneHome};
use crate::driver::codex::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_account_service_for,
};
use crate::driver::contract::account::{ProviderObservation, ProviderObserveLegs};
use crate::driver::schema::schema_parts;
use crate::driver::test_registry::NothingServed;
use crate::port::usage_sink::{
    MeteredUsage, PricedRequest, ProviderQuotaWindow, RecordedUsage, UsageSink,
};
use crate::runtime_binding::test_store::test_provider_account_id;
use crate::usage_delta_accountant::UsageAxisCounts;

/// Codex's refusal of a limits read.
fn refused_limits_read() -> (&'static str, Value) {
    (
        "account/rateLimits/read",
        json!({"error": {"code": -32603, "message": "the usage read was refused"}}),
    )
}

/// Codex's refusal of a limits read the usage server answered by refusing the sign-in, worded as
/// Codex words it.
fn sign_in_refused_limits_read() -> (&'static str, Value) {
    (
        "account/rateLimits/read",
        json!({"error": {"code": -32603, "message": "failed to fetch codex rate limits: GET \
            https://chatgpt.com/backend-api/wham/usage failed: 401 Unauthorized; \
            content-type=application/json; body={}"}}),
    )
}

/// The home's account read finding an account signed in.
fn signed_in_account_read() -> (&'static str, Value) {
    (
        "account/read",
        json!({"result": {"account": {"type": "chatgpt"}}}),
    )
}

/// Each pushed set of quota windows the usage record took, with the account it was filed under; a
/// whole set is the observer's to record, which no leg reaches.
#[derive(Default)]
struct RecordedWindows(Mutex<Vec<(ProviderAccountId, Vec<ProviderQuotaWindow>)>>);

impl UsageSink for RecordedWindows {
    fn record_metered(
        &self,
        _metered: MeteredUsage,
    ) -> BoxFuture<'_, Result<Option<RecordedUsage>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }

    fn record_cost(
        &self,
        _request: PricedRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err("the recorded windows price no request".into()) }.boxed()
    }

    fn record_quota_windows(
        &self,
        _provider: ProviderId,
        provider_account_id: ProviderAccountId,
        windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.0).push((provider_account_id, windows));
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

/// A registered Codex account whose home's own service the test scripts, and the legs over a
/// driver registry holding that service, every account resolving to another home, as the one the
/// unpinned sessions run in.
struct Fixture {
    legs: Arc<CodexAccountLegs>,
    database: TestDatabase,
    recorded: Arc<RecordedWindows>,
    scripted: ScriptedCodexService,
    account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
    _data_folder: TempDir,
}

impl Fixture {
    async fn new(observed_auth_mode: ProviderAuthMode) -> Self {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder is made");
        let (registry, _writer) = open_test_registry(&database, data_folder.path()).await;
        let minted = registry
            .mint(DESCRIPTOR.provider_id())
            .expect("the account is minted");
        let account_id = minted.account_id().clone();
        registry
            .admit(
                &minted,
                &AccountAdmission {
                    display_label: None,
                    billing_mode: BillingMode::Subscription,
                    health: Some(HealthObservation {
                        state: ProviderAccountHealthState::Authenticated,
                        observed_at: WireInstant::try_from("2026-10-29T18:00:00.000Z".to_owned())
                            .expect("a wire instant"),
                    }),
                    observed_auth_mode: Some(observed_auth_mode),
                },
            )
            .await
            .expect("the account is admitted");
        let scripted = start_scripted_account_service_for(account_id.clone());
        let codex_home = scripted.service.home().codex_home.clone();
        let other_home = OneHome(CodexServiceHome {
            codex_home: data_folder.path().join("unpinned"),
            kind: CodexHomeKind::Account(test_provider_account_id()),
        });
        let recorded = Arc::new(RecordedWindows::default());
        let usage = Arc::new(PortRegistration::new("usage"));
        assert!(
            usage
                .register(Arc::clone(&recorded) as Arc<dyn UsageSink>)
                .is_ok()
        );
        let accounts = Arc::new(PortRegistration::new("provider account registry"));
        assert!(accounts.register(Arc::new(registry)).is_ok());
        let legs = CodexAccountLegs::new(
            CodexServiceRegistry::holding_on(&scripted, Arc::new(other_home)),
            Arc::clone(&scripted.dependencies),
            CodexRateLimitFiling::new(usage),
            accounts,
            Arc::new(NothingServed),
            Arc::new(PortRegistration::new("account home lock")),
        );
        Self {
            legs,
            database,
            recorded,
            scripted,
            account_id,
            folders: ProviderAccountFolders {
                configuration_folder: codex_home.clone(),
                credential_store_folder: codex_home,
            },
            _data_folder: data_folder,
        }
    }

    // One limits read of the account's home, the home's service answering each request in turn
    // with the frame members `answers` gives beside its method, and, given `renewed_at`, rewriting
    // the home's `auth.json` with that renewal time once the first request arrives.
    async fn observe(
        &mut self,
        answers: &[(&str, Value)],
        renewed_at: Option<(&str, i64)>,
    ) -> ProviderObservation {
        let script = &mut self.scripted.script;
        let codex_home = &self.folders.configuration_folder;
        let answered = async {
            for (index, (method, answer)) in answers.iter().enumerate() {
                let request = script.next_sent().await;
                if index == 0
                    && let Some((last_refresh, expiry)) = renewed_at
                {
                    write_auth_file(codex_home, last_refresh, expiry);
                }
                assert_eq!(request["method"], *method, "{request}");
                if *method == "account/rateLimits/read" {
                    assert_eq!(
                        request["params"]["excludeResetCreditDetails"],
                        json!(true),
                        "{request}"
                    );
                }
                let mut frame = answer.clone();
                frame["jsonrpc"] = json!("2.0");
                frame["id"] = request["id"].clone();
                script.send(&frame);
            }
        };
        let (observed, ()) = tokio::join!(
            self.legs
                .observe(self.account_id.clone(), self.folders.clone()),
            answered
        );
        observed.expect("the read is answered")
    }

    // The account's stored reset credits.
    fn reset_credits(&self) -> Option<i64> {
        rusqlite::Connection::open(self.database.path())
            .expect("the database opens")
            .query_row(
                "SELECT reset_credits_available FROM provider_accounts WHERE account_id = ?",
                [self.account_id.as_str()],
                |row| row.get(0),
            )
            .expect("the account's row reads")
    }
}

// `auth.json` written into `codex_home` as Codex's `file` store writes it, its access token a
// made-up JWT whose payload claims only `exp`.
fn write_auth_file(codex_home: &std::path::Path, last_refresh: &str, access_token_expiry: i64) {
    let payload = URL_SAFE_NO_PAD.encode(json!({"exp": access_token_expiry}).to_string());
    let auth_file = json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": "e30.e30.c2ln",
            "access_token": format!("e30.{payload}.c2ln"),
            "refresh_token": "made-up",
            "account_id": "made-up",
        },
        "last_refresh": last_refresh,
    });
    std::fs::create_dir_all(codex_home).expect("the home is made");
    std::fs::write(codex_home.join("auth.json"), auth_file.to_string())
        .expect("the auth file is written");
}

/// An access token expiry long past.
const EXPIRED: i64 = 1_700_000_000;
/// An access token expiry long ahead.
const UNEXPIRED: i64 = 4_000_000_000;

// Killed by the count never reaching two, by an unexpired token counting, by the before-and-after
// comparison skipped, by a file rewritten during the read not clearing the count, and by a read
// the usage server never answered, as with no network, counting a dead renewal.
#[rstest]
#[case::a_dead_renewal_twice(EXPIRED, None, true, ProviderObservation::SignInGone)]
#[case::a_renewal_written(
    EXPIRED,
    Some(("2026-10-29T19:00:00.5Z", EXPIRED)),
    true,
    ProviderObservation::RefusedInBand
)]
#[case::no_renewal_needed(UNEXPIRED, None, true, ProviderObservation::RefusedInBand)]
#[case::offline_twice(EXPIRED, None, false, ProviderObservation::RefusedInBand)]
#[tokio::test]
async fn a_renewal_that_leaves_auth_json_unchanged_twice_reads_as_a_lost_sign_in(
    #[case] access_token_expiry: i64,
    #[case] second_read_renews: Option<(&str, i64)>,
    #[case] is_sign_in_refused: bool,
    #[case] second: ProviderObservation,
) {
    let mut fixture = Fixture::new(ProviderAuthMode::OauthSubscription).await;
    write_auth_file(
        &fixture.folders.configuration_folder,
        "2026-10-29T18:00:00.123456Z",
        access_token_expiry,
    );
    let limits_refusal = if is_sign_in_refused {
        sign_in_refused_limits_read()
    } else {
        refused_limits_read()
    };
    let answers = [limits_refusal, signed_in_account_read()];

    let first = fixture.observe(&answers, None).await;
    let observed_second = fixture.observe(&answers, second_read_renews).await;

    assert_eq!(
        (first, observed_second),
        (ProviderObservation::RefusedInBand, second)
    );
}
