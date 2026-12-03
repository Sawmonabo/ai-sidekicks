use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, Url};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    BEARER_TOKEN_TYPE, NoPersonServerEntry, ProviderSignInFailure, ProviderSignInReturn,
    ProviderSignInTakeover,
};
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::mutex_lock::lock;

use crate::client::http::McpRequestAuthorizer as _;
use crate::sign_in::service::{ProviderAccounts, SignInTarget};
use crate::sign_in::test_service::{
    FakeAuthorizationServer, FakeServerAnswers, Harness, addressed_target, harness_with,
    serve_authorization_server, server_name,
};

const PROVIDER_ACCESS_TOKEN: &str = "test-provider-access-token";
const PROVIDER_REFRESH_TOKEN: &str = "test-provider-refresh-token";
const PROVIDER_CLIENT_ID: &str = "test-provider-client";
const PROVIDER_CLIENT_SECRET: &str = "test-provider-client-secret";

/// What a scripted driver's flow does once asked.
#[derive(Clone)]
enum ScriptedFlow {
    /// Fails at once: the provider has no entry of the person's for the binding.
    NoFlow,
    /// Fails before the browser opens, with the driver's failure `failure` makes.
    FailsBeforeBrowser { failure: fn() -> DriverError },
    /// Opens the browser at its address, then completes with credentials the server at the
    /// address issued.
    Completes { issuer: String },
    /// Opens the browser at its address, then fails: with that kind of sign-in failure, or
    /// as the driver's own failure for `None`.
    Fails {
        failure: Option<ProviderSignInFailure>,
    },
}

/// The browser address every scripted flow opens.
fn scripted_browser_url() -> Url {
    Url::parse("https://login.example.com/authorize?state=test-state").expect("an address")
}

/// A driver answering every sign-in with `flow`, writing `label` into `calls` when asked.
fn scripted_driver(
    flow: ScriptedFlow,
    label: &'static str,
    calls: &Arc<Mutex<Vec<&'static str>>>,
) -> Arc<dyn ProviderDriver> {
    let calls = Arc::clone(calls);
    let mut driver = MockProviderDriver::new();
    driver
        .expect_sign_in_with_own_client()
        .returning(move |request| {
            lock(&calls).push(label);
            let flow = flow.clone();
            async move {
                let issuer = match flow {
                    ScriptedFlow::NoFlow => {
                        return Err(NoPersonServerEntry {
                            binding: request.binding,
                        }
                        .into());
                    }
                    ScriptedFlow::FailsBeforeBrowser { failure } => return Err(failure()),
                    ScriptedFlow::Completes { issuer } => issuer,
                    ScriptedFlow::Fails { failure } => {
                        request
                            .authorization_url
                            .send(scripted_browser_url())
                            .expect("the launch waits for the address");
                        return Err(failure.map_or_else(
                            || DriverError::Internal("the scripted flow failed".into()),
                            DriverError::SignInFailed,
                        ));
                    }
                };
                request
                    .authorization_url
                    .send(scripted_browser_url())
                    .expect("the launch waits for the address");
                Ok(ProviderSignInTakeover {
                    access_token: SecretString::from(PROVIDER_ACCESS_TOKEN),
                    refresh_token: Some(SecretString::from(PROVIDER_REFRESH_TOKEN)),
                    // Already past, so the first use renews it.
                    expires_at: Some(SystemTime::now() - Duration::from_secs(60)),
                    scopes: vec!["docs.read".to_owned()],
                    token_type: BEARER_TOKEN_TYPE.to_owned(),
                    client_id: PROVIDER_CLIENT_ID.to_owned(),
                    client_secret: Some(SecretString::from(PROVIDER_CLIENT_SECRET)),
                    issuer: Some(issuer),
                })
            }
            .boxed()
        });
    Arc::new(driver)
}

/// The providers the harness's registry holds, in its order.
fn registered_providers(harness: &Harness) -> Vec<ProviderId> {
    harness
        .service
        .providers
        .drivers()
        .map(|(provider, _driver)| provider.clone())
        .collect()
}

/// A user binding of `provider`'s to the fake server, with every registered provider's account.
fn provider_target(
    harness: &Harness,
    provider: &ProviderId,
    server: &FakeAuthorizationServer,
) -> (SignInTarget, ProviderAccounts) {
    let target = SignInTarget {
        binding: McpServerBindingRef::User {
            provider: provider.clone(),
            server_name: server_name(),
        },
        ..addressed_target(&server.base)
    };
    let accounts = registered_providers(harness)
        .into_iter()
        .map(|provider| (provider, test_provider_account_id()))
        .collect();
    (target, accounts)
}

/// The completion events once one is appended.
async fn settled_completions(harness: &Harness) -> Vec<Value> {
    for _ in 0..500 {
        let completions = harness.completions();
        if !completions.is_empty() {
            return completions;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no completion event was appended");
}

/// A driver with no flow for the binding that writes the redirect address its request carried
/// into `seen`, or `None` where its provider's own listener takes the return.
fn return_recording_driver(seen: &Arc<Mutex<Vec<Option<Url>>>>) -> Arc<dyn ProviderDriver> {
    let seen = Arc::clone(seen);
    let mut driver = MockProviderDriver::new();
    driver
        .expect_sign_in_with_own_client()
        .returning(move |request| {
            let redirect_url = match request.browser_return {
                ProviderSignInReturn::ThroughDaemonReceiver { redirect_url, .. } => {
                    Some(redirect_url)
                }
                ProviderSignInReturn::OwnListener => None,
            };
            lock(&seen).push(redirect_url);
            let binding = request.binding;
            async move { Err(NoPersonServerEntry { binding }.into()) }.boxed()
        });
    Arc::new(driver)
}

/// A driver whose descriptor says its flow returns to the daemon's receiver is handed the bound
/// receiver's address, even after a driver whose descriptor says no was asked first and told its
/// provider's own listener takes the return. Killed by the descriptor's word ignored either way,
/// and by a receiver bound only for the first driver asked.
#[tokio::test]
async fn only_a_driver_whose_flow_returns_to_the_daemons_receiver_is_handed_its_address() {
    let server = serve_authorization_server(FakeServerAnswers {
        is_registration_refused: true,
        ..FakeServerAnswers::default()
    })
    .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let harness = harness_with(vec![
        return_recording_driver(&seen),
        return_recording_driver(&seen),
    ])
    .await;
    // The registry's second provider's flow cannot return to the daemon's receiver; as the
    // binding's provider it is asked first.
    let providers = registered_providers(&harness);
    let (target, accounts) = provider_target(&harness, &providers[1], &server);

    let refused = harness.service.launch(&target, &[], &accounts).await;

    assert!(refused.is_err(), "no provider offers a flow");
    let seen = lock(&seen).clone();
    let [own_listener, daemon_receiver] = seen.as_slice() else {
        panic!("each provider is asked once: {seen:?}");
    };
    assert_eq!(
        *own_listener, None,
        "the driver whose provider's listener takes the return is handed no address"
    );
    assert!(
        daemon_receiver.is_some(),
        "the daemon's receiver is bound and its address handed over"
    );
}

/// A kept provider sign-in whose token ran out, its issuer written with a slash the server's
/// metadata leaves off, renews through the daemon's own store with its refresh token and its
/// client's secret, keeps that secret for the next renewal, and leaves the person's own saved
/// sign-ins byte for byte as they were. Killed by a renewal that reads or writes the person's
/// folder, by a kept sign-in that drops the refresh token or the secret, by a renewal save
/// that drops the secret, and by an issuer compared as exact text, which forgets the sign-in.
#[tokio::test]
async fn a_kept_provider_sign_in_renews_through_the_daemons_store_alone() {
    let person_home = tempfile::tempdir().expect("a person's home folder");
    let planted: Vec<(std::path::PathBuf, &[u8])> = vec![
        (
            person_home.path().join(".claude").join(".credentials.json"),
            br#"{"mcpOAuth":{"docs":{"accessToken":"test-person-token"}}}"#,
        ),
        (
            person_home.path().join(".codex").join(".credentials.json"),
            br#"{"docs":{"access_token":"test-person-token"}}"#,
        ),
    ];
    for (path, bytes) in &planted {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder is made");
        std::fs::write(path, bytes).expect("the person's file is planted");
    }
    let server = serve_authorization_server(FakeServerAnswers::default()).await;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let harness = harness_with(vec![scripted_driver(
        ScriptedFlow::Completes {
            issuer: format!("{}/", server.base),
        },
        "only",
        &calls,
    )])
    .await;
    let provider = registered_providers(&harness).remove(0);
    let (target, accounts) = provider_target(&harness, &provider, &server);
    let address = McpServerAddress::new(&server.base).expect("a server address");
    harness
        .admitted_clients
        .mark_own_client_unfinished(&harness.service.custody.test_digest(&address).await)
        .await
        .expect("the mark is recorded");
    harness
        .service
        .launch(&target, &[], &accounts)
        .await
        .expect("the provider's flow opens the browser");
    settled_completions(&harness).await;

    let authorizer = harness.authorizer(&server.base).await;
    let headers = authorizer
        .authorize(&Method::POST, &server.base, None)
        .await
        .expect("the token renews");

    assert!(headers.contains(&(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer test-access-token")
    )));
    let forms = lock(&server.token_forms).clone();
    let renewal = forms.last().expect("a token request was sent");
    for field in [
        ("grant_type", "refresh_token"),
        ("refresh_token", PROVIDER_REFRESH_TOKEN),
        ("client_id", PROVIDER_CLIENT_ID),
        ("client_secret", PROVIDER_CLIENT_SECRET),
    ] {
        assert!(
            renewal.contains(&(field.0.to_owned(), field.1.to_owned())),
            "{}",
            field.0
        );
    }
    let held = harness
        .service
        .custody
        .test_held_store(&address)
        .await
        .held()
        .await
        .expect("the keychain answers")
        .expect("the sign-in is kept");
    let held_tokens = serde_json::to_value(&held.credentials).expect("credentials write as JSON");
    assert_eq!(
        held_tokens["token_response"]["access_token"],
        "test-access-token"
    );
    assert_eq!(
        held.client_secret.as_ref().map(ExposeSecret::expose_secret),
        Some(PROVIDER_CLIENT_SECRET)
    );
    for (path, bytes) in &planted {
        assert_eq!(
            std::fs::read(path).expect("the person's file reads"),
            *bytes,
            "{}",
            path.display()
        );
    }
}

/// The own client's mark, as the admitted clients store reads it.
async fn is_own_client_unfinished(harness: &Harness, address: &McpServerAddress) -> bool {
    harness
        .admitted_clients
        .read(&harness.service.custody.test_digest(address).await)
        .await
        .expect("the admitted client reads")
        .is_some_and(|admitted| admitted.is_own_client_unfinished)
}
