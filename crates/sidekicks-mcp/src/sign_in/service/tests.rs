use std::time::Duration;

use reqwest::Url;
use rstest::rstest;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_provider::captured_logs::CapturedLogs;
use sidekicks_std::mutex_lock::lock;

use super::{AddressedServer, ProviderAccounts, SignInServer, SignInTarget};
use crate::errors::{McpRefusal, SignInLaunchError};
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

// The loopback port the receiver of the attempt behind `browser_url` listens on.
fn receiver_port(browser_url: &Url) -> u16 {
    let redirect_uri = browser_url
        .query_pairs()
        .find_map(|(name, value)| (name == "redirect_uri").then(|| value.into_owned()))
        .expect("the address names its redirect");
    Url::parse(&redirect_uri)
        .expect("the redirect is a URL")
        .port()
        .expect("the redirect carries its port")
}

async fn is_listening(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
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
    let first_port = receiver_port(&launch_to_browser(&harness, &target).await);
    assert!(is_listening(first_port).await);

    let second_port = receiver_port(&launch_to_browser(&harness, &target).await);

    assert!(!is_listening(first_port).await);
    assert!(is_listening(second_port).await);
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
    let port = receiver_port(&launch_to_browser(&harness, &target).await);

    harness.service.close().await;

    drop(
        tokio::net::TcpListener::bind(("127.0.0.1", port))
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
