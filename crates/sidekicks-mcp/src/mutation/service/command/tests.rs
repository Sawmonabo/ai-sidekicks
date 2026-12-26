use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::test_registry::first_provider;

use super::{McpCommand, McpCommandAnswer};
use crate::binding::store::McpBindingKey;
use crate::mutation::receipts::McpIntentReceipt;
use crate::mutation::receipts::tests::idempotency_key;
use crate::mutation::service::tests::{Fixture, user_binding_ref};
/// The address a sign-in serves, which its receipt never keeps.
const AUTHORIZATION_URL: &str = "https://auth.example.test/a";

/// What a test's command answers when it acts.
#[derive(Clone, Copy, Debug)]
enum Acted {
    /// Serves the address and saves the acknowledgment without it.
    Served,
    /// Refuses with the sign-in's passing failure.
    Refused,
}

impl Acted {
    fn answer(self) -> Result<McpCommandAnswer, HandlerError> {
        match self {
            Self::Served => Ok(McpCommandAnswer {
                served: json!({ "authorizationUrl": AUTHORIZATION_URL }),
                saved: json!({}),
            }),
            Self::Refused => Err(HandlerError::Refused(DomainError::new(
                "the server could not be reached",
                RefusalCode::McpServerSignInFailed,
            ))),
        }
    }
}

/// A repeated request replays its saved result without the authorization address. A different
/// request under the same key conflicts, even after the first request was refused.
#[rstest]
#[case::served(Acted::Served, Ok(json!({ "authorizationUrl": AUTHORIZATION_URL })), Ok(json!({})))]
#[case::refused(
    Acted::Refused,
    Err(Some(RefusalCode::McpServerSignInFailed)),
    Err(Some(RefusalCode::McpServerSignInFailed))
)]
#[tokio::test]
async fn a_command_runs_once_per_key_and_replays_what_it_saved(
    #[case] acted: Acted,
    #[case] first_answer: Result<Value, Option<RefusalCode>>,
    #[case] retry_answer: Result<Value, Option<RefusalCode>>,
) {
    let fixture = Fixture::new(vec![Arc::new(MockProviderDriver::new())], None).await;
    let (key, acts) = (idempotency_key(), Arc::new(AtomicUsize::new(0)));
    let request = sign_in_request(&key, "docs");
    let answered = |answer: Result<Value, HandlerError>| answer.map_err(|error| code(&Err(error)));

    let first = sign_in(&fixture, &key, &request, &acts, acted).await;
    let retry = sign_in(&fixture, &key, &request, &acts, acted).await;
    let different = sign_in(&fixture, &key, &sign_in_request(&key, "mail"), &acts, acted).await;

    assert_eq!(answered(first), first_answer);
    assert_eq!(answered(retry), retry_answer);
    assert_eq!(
        code(&different),
        Some(RefusalCode::McpServerIdempotencyConflict)
    );
    assert_eq!(acts.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.receipt_status(&key).as_deref(), Some("committed"));
    let kept_addresses = fixture.count(
        "SELECT count(*) FROM mcp_mutation_receipts WHERE response_json LIKE '%authorizationUrl%'",
    );
    assert_eq!(kept_addresses, 0);
}

/// A stopped command's key still detects a conflict before the pending receipt can be expired.
#[tokio::test]
async fn a_pending_command_key_conflicts_without_expiring_its_receipt() {
    let fixture = Fixture::new(vec![Arc::new(MockProviderDriver::new())], None).await;
    let (key, acts) = (idempotency_key(), Arc::new(AtomicUsize::new(0)));
    let first_request = sign_in_request(&key, "docs");
    begin_pending(&fixture, &key, &first_request).await;

    let other_request = sign_in_request(&key, "mail");
    let reused = sign_in(&fixture, &key, &other_request, &acts, Acted::Served).await;

    assert_eq!(
        code(&reused),
        Some(RefusalCode::McpServerIdempotencyConflict)
    );
    assert_eq!(acts.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.receipt_status(&key).as_deref(), Some("pending"));
}

/// The code a command's call was refused with, `None` where it was served or faulted.
fn code(answer: &Result<Value, HandlerError>) -> Option<RefusalCode> {
    match answer {
        Err(HandlerError::Refused(refusal)) => Some(refusal.code),
        Ok(_) | Err(HandlerError::Internal(_) | HandlerError::Canceled) => None,
    }
}

/// A sign-in request under `key` naming the server `name`; the runner reads it only for its
/// digest.
fn sign_in_request(key: &ClientUuid, name: &str) -> Value {
    json!({ "clientIdempotencyKey": key.as_str(), "serverName": name })
}

/// The binding every test's command is addressed to.
fn docs() -> McpServerBindingRef {
    user_binding_ref(&first_provider(), "docs")
}

/// Runs a sign-in under `key` with `request`, counting in `acts` each time it acts.
async fn sign_in(
    fixture: &Fixture,
    key: &ClientUuid,
    request: &Value,
    acts: &Arc<AtomicUsize>,
    acted: Acted,
) -> Result<Value, HandlerError> {
    fixture
        .service
        .run_command(McpCommand::SignIn, key, request, &docs(), || async {
            acts.fetch_add(1, Ordering::SeqCst);
            acted.answer()
        })
        .await
}

/// Leaves a sign-in's intent under `key` for `request` `pending`, as a stopped daemon leaves it.
async fn begin_pending(fixture: &Fixture, key: &ClientUuid, request: &Value) {
    let service = &fixture.service;
    let receipt_key = service
        .receipt_keys
        .read(&service.key_locks)
        .await
        .expect("the receipt key reads");
    let request_digest = receipt_key
        .digest_request(key, McpCommand::SignIn.method(), request)
        .expect("the request digests");
    let intent = McpIntentReceipt {
        idempotency_key: key.clone(),
        operation: McpCommand::SignIn.method().to_owned(),
        binding: McpBindingKey::of(&docs()),
        request_digest,
        selection_digest: None,
        before_digest: None,
        after_digest: None,
        wanted_enabled: None,
        project_root: None,
        tool_change: None,
        has_secret_args: None,
    };
    service
        .parts
        .receipts
        .begin(&intent)
        .await
        .expect("the intent begins");
}
