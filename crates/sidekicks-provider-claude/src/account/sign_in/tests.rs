use std::path::Path;
use std::sync::Weak;
use std::time::Duration;

use futures::StreamExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::NO_BROWSER_OPENER;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::driver::contract::account::{
    ProviderSignInEnd, ProviderSignInLegs, ProviderSignInStart,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::file::atomic_write::write_file_atomically;

use crate::account::{ClaudeAccountLegs, test_account_legs};
use crate::session::scripted::claude_test_driver_services;

mod failed_stop;

/// The address the stand-in's sign-in page sits at.
const SIGN_IN_ADDRESS: &str = "https://claude.ai/oauth/authorize?code=true&state=test";

/// The code the person pastes.
const PASTED_CODE: &str = "pasted-code-7f3a#state-test";

/// The browser opener the person's own environment names.
const OWN_BROWSER: &str = "/opt/own/browser";

/// How long a test waits on the stand-in.
const WAIT: Duration = Duration::from_secs(10);

// The provider keeps the control stream open until the caller reads the callback reply.
fn login_stand_in(folder: &Path, address: &str) -> String {
    let authenticate = serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": "sign-in-authenticate",
            "response": { "manualUrl": address, "automaticUrl": "https://claude.ai/automatic" }
        }
    });
    let callback = serde_json::json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": "sign-in-callback", "response": {} }
    });
    format!(
        r#"#!/bin/sh
env > '{folder}/environment'
echo $$ > '{folder}/pid'
IFS= read -r request || exit 1
case "$request" in *claude_authenticate*) ;; *) exit 1 ;; esac
printf '%s\n' '{authenticate}'
IFS= read -r request || exit 1
printf '%s\n' "$request" > '{folder}/callback'
printf '%s\n' '{callback}'
while IFS= read -r ignored; do :; done
"#,
        folder = folder.display(),
    )
}

// The legs over a `claude` stand-in running `script`, in an environment holding the person's
// own browser, a display, every variable that signs in ahead of a home and a custom host.
async fn legs_running(root: &Path, script: String) -> ClaudeAccountLegs {
    let programs = root.join("programs");
    tokio::fs::create_dir_all(&programs)
        .await
        .expect("the programs folder is made");
    write_file_atomically(&programs.join("claude"), script, 0o755)
        .await
        .expect("the stand-in is written");
    let mut services = claude_test_driver_services();
    services.data_folder = root.join("data");
    services.provider_scratch_folder = root.join("scratch");
    services.home_folder = root.join("own-home");
    let base_environment = [
        (
            "PATH".to_owned(),
            format!("{}:/usr/bin:/bin", programs.display()),
        ),
        ("BROWSER".to_owned(), OWN_BROWSER.to_owned()),
        ("DISPLAY".to_owned(), ":0".to_owned()),
        (
            "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            "sk-ant-oat01-own".to_owned(),
        ),
        (
            "ANTHROPIC_API_KEY".to_owned(),
            "sk-ant-api03-own".to_owned(),
        ),
        (
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN".to_owned(),
            "own-refresh".to_owned(),
        ),
        (
            "CLAUDE_CODE_CUSTOM_OAUTH_URL".to_owned(),
            "https://sign-in.example.test".to_owned(),
        ),
    ];
    // The command appears on PATH after the driver starts, as it does after an install.
    let login = sidekicks_platforms::LoginEnvironmentSender::new([].into());
    services.base_environment = sidekicks_platforms::LoginEnvironment::new(&login);
    let legs = test_account_legs(&services, Weak::new());
    drop(login.send_replace(base_environment.into()));
    legs
}

fn home(root: &Path) -> CredentialHome {
    let home = root.join("account");
    std::fs::create_dir_all(home.join("store")).expect("the account's store is made");
    CredentialHome::existing(home, Some(&crate::DESCRIPTOR)).expect("the account is selected")
}

fn code() -> FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN> {
    FreeFormText::new(PASTED_CODE.to_owned()).expect("a code is free-form text")
}

// An incomplete paste leaves the same prompt and callback available. The flow keeps the
// person's credentials and browser opener out of the device-code process.
#[tokio::test]
async fn device_sign_in_accepts_a_corrected_paste_without_exposing_credentials() {
    let root = tempfile::tempdir().expect("a scratch folder is made");
    let record = root.path().join("record");
    tokio::fs::create_dir_all(&record)
        .await
        .expect("the record folder is made");
    let legs = legs_running(root.path(), login_stand_in(&record, SIGN_IN_ADDRESS)).await;
    let recorded = RecordedEvents::default();
    let _recording = recorded.record_until_dropped();

    let mut handle = legs
        .start_sign_in(
            test_provider_account_id(),
            home(root.path()),
            ProviderSignInArm::DeviceCode,
            &mut ProviderSignInStart::new(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("the sign-in starts");
    assert_eq!(handle.verification_uri.as_str(), SIGN_IN_ADDRESS);
    tokio::time::timeout(WAIT, handle.code_prompts.next())
        .await
        .expect("the prompt arrives")
        .expect("the flow waits for a code");
    let partial = FreeFormText::new("incomplete".to_owned()).expect("the paste is text");
    assert!(handle.input.prepare_code(partial).is_none());
    handle
        .input
        .prepare_code(code())
        .expect("the paste is complete")
        .await
        .expect("the code is written");
    let end = tokio::time::timeout(WAIT, handle.completion)
        .await
        .expect("the flow ends");

    assert_eq!(end, ProviderSignInEnd::Finished);
    let taken = tokio::fs::read(record.join("callback"))
        .await
        .expect("the callback was sent");
    let frame: serde_json::Value = serde_json::from_slice(&taken).expect("the callback reads");
    let request = &frame["request"];
    assert_eq!(request["subtype"], "claude_oauth_callback");
    let (code, state) = PASTED_CODE
        .split_once('#')
        .expect("the paste has both fields");
    assert_eq!(request["authorizationCode"], code);
    assert_eq!(request["state"], state);
    let environment = tokio::fs::read_to_string(record.join("environment"))
        .await
        .expect("the stand-in recorded its environment");
    assert!(
        environment
            .lines()
            .any(|line| line == format!("BROWSER={NO_BROWSER_OPENER}")),
        "the opener is the no-op browser: {environment}"
    );
    assert!(
        environment
            .lines()
            .any(|line| { line == "CLAUDE_CODE_CUSTOM_OAUTH_URL=https://sign-in.example.test" })
    );
    for removed in [
        "CLAUDE_CODE_OAUTH_TOKEN=",
        "ANTHROPIC_API_KEY=",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN=",
    ] {
        assert!(
            !environment.lines().any(|line| line.starts_with(removed)),
            "{removed} reached the sign-in"
        );
    }
    assert!(
        recorded
            .texts()
            .iter()
            .all(|text| !text.contains(code) && !text.contains(state)),
        "the code reached a log line"
    );
}

#[tokio::test]
async fn a_sign_in_address_on_another_host_refuses_and_stops_the_child() {
    let elsewhere = tempfile::tempdir().expect("a scratch folder is made");
    let record = elsewhere.path().join("record");
    tokio::fs::create_dir_all(&record)
        .await
        .expect("the record folder is made");
    let legs = legs_running(
        elsewhere.path(),
        login_stand_in(&record, "https://claude.com.example.test/oauth"),
    )
    .await;
    let error = legs
        .start_sign_in(
            test_provider_account_id(),
            home(elsewhere.path()),
            ProviderSignInArm::DeviceCode,
            &mut ProviderSignInStart::new(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .err()
        .expect("an address on another host fails the start");
    assert!(matches!(
        error,
        DriverError::Refused(refusal) if refusal.code == RefusalCode::ProviderUnavailable
    ));
    let pid = tokio::fs::read_to_string(record.join("pid"))
        .await
        .expect("the stand-in recorded its process id");
    let is_running = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .expect("kill runs")
        .success();
    assert!(!is_running, "the refused flow's child is gone");
}
