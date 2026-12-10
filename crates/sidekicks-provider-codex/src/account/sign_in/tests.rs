use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::ProviderSignInArm;
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::account::registry::open_test_registry;
use sidekicks_provider::driver::contract::account::{ProviderSignInEnd, ProviderSignInLegs};
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::test_registry::NothingServed;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::test_file::TestDatabase;

use crate::account::CodexAccountLegs;
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, bind_test_listener, next_socket_request, send_on_socket,
    start_scripted_codex_service,
};
use crate::session::side_questions::test_copies::{CopySocket, accept_copy};

/// The device-code login the stand-in starts.
const DEVICE_LOGIN: &str = "login-device";

/// How long a test waits on the daemon.
const WAIT: Duration = Duration::from_secs(10);

// Killed by the arm read from anything but the argument (Codex is sent `chatgpt`), by a completion
// with no id or another id taken as this login's, by a device code or bound dropped from the
// handle, and by an observe that reads anything but the status the finished login read on its own
// connection, or reads it twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_code_sign_in_runs_the_arm_it_is_given_and_ends_only_on_its_own_completion() {
    let scripted = start_scripted_codex_service();
    let Some(listener) = bind_test_listener(scripted.service.socket_path()) else {
        return;
    };
    let (legs, _registry) = legs_holding(&scripted).await;
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(async move {
        let mut socket = accept_copy(&listener).await;
        let params = answer_start(&mut socket, device_reply()).await;
        send_on_socket(&mut socket, completed(None, true)).await;
        send_on_socket(&mut socket, completed(Some("login-other"), true)).await;
        released.await.expect("the test releases the login");
        send_on_socket(&mut socket, completed(Some(DEVICE_LOGIN), true)).await;
        answer_account_read(&mut socket).await;
        params
    });

    let handle = legs
        .start_sign_in(
            test_provider_account_id(),
            home(&scripted),
            ProviderSignInArm::DeviceCode,
        )
        .await
        .expect("the sign-in starts");
    assert_eq!(
        handle.verification_uri.as_str(),
        "https://auth.openai.com/codex/device"
    );
    assert_eq!(
        handle.user_code.as_ref().map(FreeFormText::as_str),
        Some("ABCD-1234")
    );
    assert!(
        handle.expires_at.is_some(),
        "the device wait bounds the attempt"
    );
    assert!(!handle.is_browser_opened_by_provider);
    let mut completion = handle.completion;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut completion)
            .await
            .is_err(),
        "a completion with no id or another id leaves the attempt pending"
    );
    release.send(()).expect("the stand-in waits");

    let end = tokio::time::timeout(WAIT, completion)
        .await
        .expect("the login ends");
    assert_eq!(end, ProviderSignInEnd::Finished);
    let params = tokio::time::timeout(WAIT, served)
        .await
        .expect("the stand-in served the login")
        .expect("the stand-in ran");
    assert_eq!(params, json!({"type": "chatgptDeviceCode"}));
    let observed = legs
        .observe_sign_in(test_provider_account_id(), home(&scripted))
        .await
        .expect("the finished login's read is kept");
    assert_eq!(
        observed.health.state,
        ProviderAccountHealthState::Authenticated
    );
    assert!(observed.is_account_named, "the plan names the account");
    assert_eq!(
        observed.observed_auth_mode,
        Some(ProviderAuthMode::OauthSubscription)
    );
    legs.observe_sign_in(test_provider_account_id(), home(&scripted))
        .await
        .expect_err("the read is taken by the first observe");
}

// Killed by Codex declaring no machine slot, which lets two browser sign-ins collide on Codex's one
// callback port, and by one declared for the device-code arm, which refuses a device-code start for
// no reason.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_browser_sign_in_holds_the_machine_s_one_callback_port() {
    let scripted = start_scripted_codex_service();
    let (legs, _registry) = legs_holding(&scripted).await;

    assert!(legs.is_one_per_machine(ProviderSignInArm::Browser));
    assert!(!legs.is_one_per_machine(ProviderSignInArm::DeviceCode));
}

// Killed by a cancel that sends nothing to Codex, which would hold its sign-in until it timed out,
// and by a cancel of a login Codex had already ended read or answered as canceled (its completion
// is the end, and the cancel answers `notFound`).
#[rstest]
#[case::running(
    "canceled",
    SignInAttemptCancelStatus::Canceled,
    ProviderSignInEnd::Canceled
)]
#[case::already_ended(
    "notFound",
    SignInAttemptCancelStatus::NotFound,
    ProviderSignInEnd::Finished
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_sends_codex_s_own_cancel_for_this_login(
    #[case] status: &'static str,
    #[case] answered: SignInAttemptCancelStatus,
    #[case] expected: ProviderSignInEnd,
) {
    let scripted = start_scripted_codex_service();
    let Some(listener) = bind_test_listener(scripted.service.socket_path()) else {
        return;
    };
    let (legs, _registry) = legs_holding(&scripted).await;
    let served = tokio::spawn(async move {
        let mut socket = accept_copy(&listener).await;
        answer_start(&mut socket, device_reply()).await;
        let cancel = next_socket_request(&mut socket).await;
        send_on_socket(
            &mut socket,
            json!({"id": cancel["id"], "result": {"status": status}}),
        )
        .await;
        if status == "notFound" {
            send_on_socket(&mut socket, completed(Some(DEVICE_LOGIN), true)).await;
            answer_account_read(&mut socket).await;
        }
        cancel
    });

    let handle = legs
        .start_sign_in(
            test_provider_account_id(),
            home(&scripted),
            ProviderSignInArm::DeviceCode,
        )
        .await
        .expect("the sign-in starts");
    let canceled = handle.input.cancel().await.expect("the cancel is sent");
    let end = tokio::time::timeout(WAIT, handle.completion)
        .await
        .expect("the login ends");

    assert_eq!(canceled, answered);
    assert_eq!(end, expected);
    let cancel = tokio::time::timeout(WAIT, served)
        .await
        .expect("the stand-in served the cancel")
        .expect("the stand-in ran");
    assert_eq!(cancel["method"], "account/login/cancel");
    assert_eq!(cancel["params"], json!({"loginId": DEVICE_LOGIN}));
}

// The legs over the scripted service, which serves the account's home, so every act runs on it,
// with the registry's database and folder they keep.
async fn legs_holding(
    scripted: &ScriptedCodexService,
) -> (Arc<CodexAccountLegs>, (TestDatabase, tempfile::TempDir)) {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let database = TestDatabase::new(schema_parts());
    let (registry, _writer) = open_test_registry(
        &database,
        folder.path(),
        Arc::new(crate::descriptor::find_codex_descriptor),
    )
    .await;
    let accounts = Arc::new(PortRegistration::new("provider account registry"));
    assert!(accounts.register(Arc::new(registry)).is_ok());
    let legs = CodexAccountLegs::new(
        CodexServiceRegistry::holding(scripted),
        Arc::clone(&scripted.dependencies),
        CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
        accounts,
        Arc::new(NothingServed),
        Arc::new(PortRegistration::new("account home lock")),
    );
    (legs, (database, folder))
}

fn home(scripted: &ScriptedCodexService) -> CredentialHome {
    CredentialHome::at(scripted.service.home().codex_home.clone())
}

// Answers the login's start with `reply` as Codex does, answering the start's params.
async fn answer_start(socket: &mut CopySocket, reply: Value) -> Value {
    let start = next_socket_request(socket).await;
    assert_eq!(start["method"], "account/login/start");
    send_on_socket(socket, json!({"id": start["id"], "result": reply})).await;
    start["params"].clone()
}

// Answers the finished login's account read on its own connection with a `ChatGPT` sign-in Codex
// names by its plan.
async fn answer_account_read(socket: &mut CopySocket) {
    let read = next_socket_request(socket).await;
    assert_eq!(read["method"], "account/read");
    send_on_socket(
        socket,
        json!({"id": read["id"], "result": {"account": {"type": "chatgpt", "planType": "plus"},
            "requiresOpenaiAuth": true}}),
    )
    .await;
}

fn device_reply() -> Value {
    json!({"type": "chatgptDeviceCode", "loginId": DEVICE_LOGIN,
        "verificationUrl": "https://auth.openai.com/codex/device", "userCode": "ABCD-1234"})
}

fn completed(login_id: Option<&str>, success: bool) -> Value {
    json!({"jsonrpc": "2.0", "method": "account/login/completed",
        "params": {"loginId": login_id, "success": success, "error": null}})
}
