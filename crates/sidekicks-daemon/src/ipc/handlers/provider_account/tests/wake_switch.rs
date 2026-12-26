//! A single machine switch controls the account observer's wake helper.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{
    MachineSettingsRead, MachineSettingsReading, MachineSettingsUpdate,
    MachineSettingsUpdateResponse,
};
use sidekicks_contracts::method::Method as _;
use sidekicks_ipc::call_fixtures::{context, request};
use sidekicks_ipc::registry::{Dispatch as _, DispatchError};
use sidekicks_platforms::WakeHelperStatus;
use sidekicks_provider::account::wake_helper::{ScriptedWakeHelper, WakeHelperCall};

use super::MethodInputs;

#[tokio::test]
async fn a_refused_install_leaves_the_wake_switch_off_and_says_why() {
    let helper = Arc::new(ScriptedWakeHelper::new(WakeHelperStatus::Missing));
    helper.refuse_installs();
    let inputs = MethodInputs::new(Arc::clone(&helper)).await;
    inputs.register_token_account().await;

    let Err(DispatchError::Refused(refusal)) = inputs
        .registry
        .dispatch(
            request(
                MachineSettingsUpdate::DESCRIPTOR.method,
                Some(&json!({
                    "change": { "wakeForWindowStart": true }
                })),
            ),
            context(1),
        )
        .await
    else {
        panic!("the refused install must be reported");
    };
    assert_eq!(refusal.code, RefusalCode::MachineWakeHelperInstallFailed);
    assert!(refusal.message.contains("administrator password"));
    assert_eq!(helper.calls(), [WakeHelperCall::Install]);
    let stored: MachineSettingsReading = inputs
        .call(MachineSettingsRead::DESCRIPTOR.method, &json!({}))
        .await;
    assert!(!stored.settings.wake_for_window_start);
}

#[tokio::test]
async fn turning_wake_off_removes_the_installed_helper() {
    let helper = Arc::new(ScriptedWakeHelper::new(WakeHelperStatus::Installed));
    let inputs = MethodInputs::new(Arc::clone(&helper)).await;
    inputs.register_token_account().await;
    for enabled in [true, false] {
        let updated: MachineSettingsUpdateResponse = inputs
            .call(
                MachineSettingsUpdate::DESCRIPTOR.method,
                &json!({ "change": { "wakeForWindowStart": enabled } }),
            )
            .await;
        assert_eq!(updated.settings.wake_for_window_start, enabled);
    }
    assert_eq!(helper.calls(), [WakeHelperCall::Uninstall]);
}
