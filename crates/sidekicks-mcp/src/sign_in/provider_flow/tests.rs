use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, Url};
use secrecy::{ExposeSecret, SecretString};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::driver::contract::sign_in::{
    BEARER_TOKEN_TYPE, NoPersonServerEntry, ProviderSignInReturn, ProviderSignInTakeover,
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

/// A driver completing sign-in with expired credentials from `issuer`.
fn signing_in_driver(issuer: String) -> Arc<dyn ProviderDriver> {
    let mut driver = MockProviderDriver::new();
    driver
        .expect_sign_in_with_own_client()
        .returning(move |request| {
            let issuer = issuer.clone();
            async move {
                request
                    .authorization_url
                    .send(
                        Url::parse("https://login.example.com/authorize?state=test-state")
                            .expect("an address"),
                    )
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
    let accounts = harness
        .service
        .providers
        .drivers()
        .map(|(provider, _)| (provider.clone(), test_provider_account_id()))
        .collect();
    (target, accounts)
}

/// Waits for the sign-in's completion event.
async fn wait_for_completion(harness: &Harness) {
    for _ in 0..500 {
        if !harness.completions().is_empty() {
            return;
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
    let (provider, _) = harness
        .service
        .providers
        .drivers()
        .nth(1)
        .expect("the registry has two providers");
    let (target, accounts) = provider_target(&harness, provider, &server);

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

/// A provider sign-in with an expired token renews from the daemon's saved credentials. Its issuer
/// has an extra trailing slash, and its client secret remains available for subsequent renewals.
#[tokio::test]
async fn a_kept_provider_sign_in_renews_through_the_daemons_store_alone() {
    let server = serve_authorization_server(FakeServerAnswers::default()).await;
    let harness = harness_with(vec![signing_in_driver(format!("{}/", server.base))]).await;
    let (provider, _) = harness
        .service
        .providers
        .drivers()
        .next()
        .expect("the registry has one provider");
    let (target, accounts) = provider_target(&harness, provider, &server);
    let address = McpServerAddress::new(&server.base).expect("a server address");
    harness
        .admitted_clients
        .mark_own_client_unfinished(&harness.service.custody.test_digest(&address).await)
        .await
        .expect("the unfinished daemon flow is recorded");
    let browser_url = harness
        .service
        .launch(&target, &[], &accounts)
        .await
        .expect("the provider's flow opens the browser");
    assert_eq!(
        browser_url.as_str(),
        "https://login.example.com/authorize?state=test-state"
    );
    wait_for_completion(&harness).await;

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
}
