use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::{
    BillingMode, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::account::registry::{
    AccountAdmission, HealthObservation, open_test_registry,
};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{ProviderObservation, ProviderObserveLegs};
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::test_registry::NothingServed;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;

use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::{CodexServiceRegistry, OneHome};
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_account_service_for,
};

/// An access token expiry long past.
const EXPIRED: i64 = 1_700_000_000;
/// An access token expiry long ahead.
const UNEXPIRED: i64 = 4_000_000_000;

/// A registered Codex account whose home's own service the test scripts, and the legs over a
/// driver registry holding that service, every account resolving to another home, as the one the
/// unpinned sessions run in.
struct Fixture {
    legs: Arc<CodexAccountLegs>,
    _database: TestDatabase,
    scripted: ScriptedCodexService,
    account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
    _data_folder: TempDir,
}

impl Fixture {
    async fn new(observed_auth_mode: ProviderAuthMode) -> Self {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder is made");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(crate::descriptor::find_codex_descriptor),
        )
        .await;
        let minted = registry
            .mint(DESCRIPTOR.provider_id())
            .await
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
        std::fs::create_dir_all(&codex_home).expect("the scripted account folder exists");
        let other_home = OneHome(CodexServiceHome {
            codex_home: data_folder.path().join("unpinned"),
            kind: CodexHomeKind::Account(test_provider_account_id()),
        });
        let accounts = Arc::new(PortRegistration::new("provider account registry"));
        assert!(accounts.register(Arc::new(registry)).is_ok());
        let legs = CodexAccountLegs::new(
            CodexServiceRegistry::holding_on(&scripted, Arc::new(other_home)),
            Arc::clone(&scripted.dependencies),
            CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
            accounts,
            Arc::new(NothingServed),
            Arc::new(PortRegistration::new("account home lock")),
        );
        Self {
            legs,
            _database: database,
            scripted,
            account_id,
            folders: ProviderAccountFolders::existing(&codex_home, &codex_home)
                .expect("the account's folders are identified"),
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
}

// Killed by the count never reaching two, by an unexpired token counting, by the before-and-after
// comparison skipped, by a file rewritten during the read not clearing the count, and by a read
// the usage server never answered, as with no network, counting a dead renewal.
#[rstest]
#[case::a_dead_renewal_twice(EXPIRED, None, true, ProviderObservation::SignInGone { reason: None })]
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
    let mut observed_second = fixture.observe(&answers, second_read_renews).await;
    if let ProviderObservation::SignInGone { reason } = &mut observed_second {
        let reason = reason
            .take()
            .expect("the refusal reaches the account switch");
        assert!(reason.as_str().contains("Unauthorized"));
        assert!(!reason.as_str().contains("https://"));
        assert!(!reason.as_str().contains("body="));
    }

    assert_eq!(
        (first, observed_second),
        (ProviderObservation::RefusedInBand, second)
    );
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
