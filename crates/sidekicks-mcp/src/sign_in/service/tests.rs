use std::time::Duration;

use reqwest::header::CACHE_CONTROL;
use reqwest::{Client, StatusCode, Url};
use rstest::rstest;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_provider::captured_logs::CapturedLogs;
use sidekicks_std::mutex_lock::lock;

use super::{AddressedServer, ProviderAccounts, SignInServer, SignInTarget};
use crate::errors::{McpRefusal, SignInLaunchError};
use crate::oauth::address::{is_loopback_ip, literal_ip};
use crate::sign_in::test_service::{
    FakeServerAnswers, Harness, addressed_target, harness, launch_to_browser,
    serve_authorization_server,
};

// The values of the browser address's parameter `name`, in order.
fn parameters(browser_url: &Url, name: &str) -> Vec<String> {
    browser_url
        .query_pairs()
        .filter(|(parameter, _value)| parameter == name)
        .map(|(_parameter, value)| value.into_owned())
        .collect()
}

// The callback addressed to the attempt's loopback receiver.
fn receiver_url(browser_url: &Url) -> Url {
    let redirect = parameters(browser_url, "redirect_uri");
    let [redirect] = redirect.as_slice() else {
        panic!("the address names one redirect");
    };
    let url = Url::parse(redirect).expect("the redirect is a URL");
    assert_eq!(url.scheme(), "http");
    assert!(literal_ip(&url).is_some_and(is_loopback_ip));
    url
}

// A callback without parameters gets the receiver's rejection and leaves the attempt waiting.
async fn assert_receiver_responds(client: &Client, url: &Url) {
    let response = client
        .get(url.clone())
        .send()
        .await
        .expect("the redirect receiver answers");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
}

// The waiting attempt's mark, once the database writer kept it, bounded on the real clock.
async fn is_marked_unfinished(harness: &Harness, address: &McpServerAddress) -> bool {
    for _ in 0..500 {
        let is_marked = harness
            .admitted_clients
            .read(&harness.service.custody.test_digest(address).await)
            .await
            .expect("the admitted client reads")
            .is_some_and(|admitted| admitted.is_own_client_unfinished);
        if is_marked {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// A second press while an attempt waits is the person trying the daemon's own client again:
/// the first attempt's listener closes, nothing is marked or appended, and the second press
/// opens the own client's browser again. Killed by marking the replaced attempt unfinished
/// (a row is written), and by keeping the first listener open.
#[tokio::test]
async fn a_second_launch_for_a_server_closes_the_first_attempt_and_marks_nothing() {
    let server = serve_authorization_server(FakeServerAnswers::default()).await;
    let harness = harness().await;
    let target = addressed_target(&server.base);
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .expect("a loopback HTTP client");
    let first = receiver_url(&launch_to_browser(&harness, &target).await);
    assert_receiver_responds(&client, &first).await;

    let second = receiver_url(&launch_to_browser(&harness, &target).await);

    // Cancellation closes the first receiver asynchronously. A forwarded socket can still open.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.get(first.clone()).send().await {
                Err(error) if !error.is_timeout() => break,
                Err(error) => panic!("the replaced receiver stalled: {error}"),
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the replaced receiver stops answering HTTP");
    assert_receiver_responds(&client, &second).await;
    let address = McpServerAddress::new(&server.base).expect("a server address");
    assert_eq!(
        harness
            .admitted_clients
            .read(&harness.service.custody.test_digest(&address).await)
            .await
            .expect("the admitted client reads"),
        None
    );
    // A replaced attempt appends nothing.
    assert_eq!(harness.completions(), Vec::<serde_json::Value>::new());
}

/// The daemon's stop ends a waiting attempt: its port is free to bind again, the daemon's own
/// client is marked unfinished, nothing is appended, and a launch after it keeps no attempt.
/// Killed by a close that leaves the listener open (the bind fails), by a completion appended at
/// the close, and by a launch after the close that keeps its attempt.
#[tokio::test]
async fn a_closed_service_frees_its_attempts_port_and_opens_no_attempt_after() {
    let server = serve_authorization_server(FakeServerAnswers::default()).await;
    let harness = harness().await;
    let target = addressed_target(&server.base);
    let receiver = receiver_url(&launch_to_browser(&harness, &target).await);
    let ip = literal_ip(&receiver).expect("the receiver has a loopback address");
    let port = receiver.port().expect("the redirect carries its port");

    harness.service.close().await;

    drop(
        tokio::net::TcpListener::bind((ip, port))
            .await
            .expect("the attempt's port is free again"),
    );
    let address = McpServerAddress::new(&server.base).expect("a server address");
    assert!(is_marked_unfinished(&harness, &address).await);
    assert_eq!(harness.completions(), Vec::<serde_json::Value>::new());
    let refusal = harness
        .service
        .launch(&target, &[], &ProviderAccounts::new())
        .await;
    assert!(matches!(
        refusal,
        Err(SignInLaunchError::Refused(
            McpRefusal::ServerSignInFailed { .. }
        ))
    ));
    assert!(super::lock(&harness.service.attempts).by_server.is_empty());
}

// A named metadata address that does not read is logged by its origin alone, its query never,
// and the sign-in discovers the metadata. Killed by the network error logged with its address
// (`unreachable`) and by the refused address printed whole (`refused`).
#[rstest]
#[case::unreachable("http://127.0.0.1:9/metadata?key=metadata-secret")]
#[case::refused("http://169.254.169.254/metadata?key=metadata-secret")]
#[tokio::test]
async fn a_named_metadata_address_that_does_not_read_logs_no_query(#[case] named: &str) {
    let server = serve_authorization_server(FakeServerAnswers::default()).await;
    let harness = harness().await;
    let target = SignInTarget {
        server: SignInServer::Address(Box::new(AddressedServer::new(
            McpServerAddress::new(&server.base).expect("a server address"),
            None,
            None,
            Some(Url::parse(named).expect("a URL")),
            true,
        ))),
        ..addressed_target(&server.base)
    };
    let (logs, _capture) = CapturedLogs::start();

    let launched = harness
        .service
        .launch(&target, &[], &ProviderAccounts::new())
        .await;

    assert!(launched.is_ok(), "the sign-in discovers the metadata");
    let text = logs.text();
    assert!(text.contains("the sign-in discovers it"), "{text}");
    assert!(
        !text.contains("metadata-secret") && !text.contains("/metadata?"),
        "{text}"
    );
}
