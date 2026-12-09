//! Bringing a session's process up: a failed start, the model check, the mode it starts in, a
//! resume's place in its conversation, and the handshake a resumed conversation reads.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::RUNS_COMMAND_WRAPPER;
use sidekicks_provider::command::channel::command_channel_root;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, CreateSessionParams, SessionCloseCause,
};
use sidekicks_provider::driver::test_registry::new_session_id;

use crate::account::credentials::SECURE_STORAGE_FOLDER_VARIABLE;
use crate::session::scripted::channel::{ScriptedChannel, ScriptedWrite};
use crate::session::scripted::driver::{ScriptedDriver, create_params};
use crate::session::scripted::settle;
use crate::spawn::launch::ClaudeLaunchError;

// Killed by a failed spawn that leaves the command channel it opened: its folder stays under the
// root, and the session's next spawn would take it as held.
#[tokio::test]
async fn a_channel_opened_for_a_spawn_that_fails_is_closed() {
    if !RUNS_COMMAND_WRAPPER {
        return;
    }
    let fixture = ScriptedDriver::new();
    fixture.register_running_commands();
    let session_id = new_session_id();
    fixture.starts.script_failed_session("the spawn failed");

    let failure = fixture
        .driver
        .create_session(create_params(session_id))
        .await
        .expect_err("the scripted spawn fails");
    assert!(
        matches!(
            &failure,
            DriverError::Internal(source)
                if matches!(
                    source.downcast_ref::<ClaudeLaunchError>(),
                    Some(ClaudeLaunchError::Spawn(_))
                )
        ),
        "the channel opened before the failed spawn: {failure:?}"
    );

    let session_folder =
        command_channel_root(&fixture.services.data_folder).join(session_id.to_string());
    let left = match std::fs::read_dir(&session_folder) {
        Ok(entries) => entries.count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("the session's channel folder reads: {error}"),
    };
    assert_eq!(left, 0, "the failed spawn's channel was left open");
}

// Killed by a failed bring-up leaving its claim behind, which refuses the next create, and by a
// close that finds a bring-up in flight returning before it settles, which leaves its process
// running with no session to close it.
#[tokio::test(start_paused = true)]
async fn a_failed_bring_up_frees_its_claim_and_a_close_waits_for_one_in_flight() {
    let fixture = ScriptedDriver::new();
    let session_id = new_session_id();
    fixture.starts.script_failed_session("the spawn failed");
    assert!(
        fixture
            .driver
            .create_session(create_params(session_id))
            .await
            .is_err()
    );
    let channel = Arc::new(ScriptedChannel::default());
    fixture.starts.script_session(Arc::clone(&channel));
    let release = fixture.starts.hold_next_session_start();
    let driver = Arc::clone(&fixture.driver);
    let create =
        tokio::spawn(async move { driver.create_session(create_params(session_id)).await });
    fixture.starts.wait_for_starts(1).await;
    let driver = Arc::clone(&fixture.driver);
    let close = tokio::spawn(async move {
        driver
            .close_session(CloseSessionParams {
                session_id,
                cause: SessionCloseCause::Person,
            })
            .await
    });
    settle().await;
    assert!(!channel.writes().contains(&ScriptedWrite::Terminate));

    drop(release);
    create
        .await
        .expect("the create runs")
        .expect("the create succeeds");
    close
        .await
        .expect("the close runs")
        .expect("the close succeeds");

    assert!(channel.writes().contains(&ScriptedWrite::Terminate));
    assert!(fixture.driver.starts_process(session_id));
}

// Two sessions brought up at once on two accounts of the provider each start on their own
// account's credential store and neither on the other's. Killed by one account's folders reused
// for the other session's start.
#[tokio::test]
async fn two_sessions_on_two_accounts_brought_up_at_once_each_sign_in_to_their_own() {
    let fixture = ScriptedDriver::new();
    let stores: Vec<(ProviderAccountId, String)> = ["first", "second"]
        .into_iter()
        .map(|name| {
            let account = ProviderAccountId::new(name.to_owned()).expect("an account id fits");
            let root = fixture.folder.path().join(name);
            let folders = ProviderAccountFolders {
                configuration_folder: root.join("home"),
                credential_store_folder: root.join("store"),
            };
            let store = folders
                .credential_store_folder
                .to_string_lossy()
                .into_owned();
            fixture.accounts.register(account.clone(), folders, None);
            (account, store)
        })
        .collect();
    for _ in &stores {
        fixture
            .starts
            .script_session(Arc::new(ScriptedChannel::default()));
    }

    let created = futures::future::join_all(stores.iter().map(|(account, _)| {
        fixture.driver.create_session(CreateSessionParams {
            provider_account_id: account.clone(),
            ..create_params(new_session_id())
        })
    }))
    .await;

    assert!(created.iter().all(Result::is_ok), "both sessions open");
    let settings_file = fixture.folder.path().join("first/home/settings.json");
    let settings: Value = serde_json::from_slice(
        &std::fs::read(settings_file).expect("the managed account's settings were written"),
    )
    .expect("the managed account's settings are JSON");
    assert_eq!(settings["cleanupPeriodDays"], 36_500);
    fixture.starts.wait_for_starts(stores.len()).await;
    let started = fixture.starts.take_started();
    assert_eq!(started.len(), stores.len());
    for start in started {
        let account = start.account.read().expect("each start names its account");
        let (_, own_store) = stores
            .iter()
            .find(|(id, _)| *id == account)
            .expect("each start is on a registered account");
        let store = start
            .environment
            .iter()
            .find(|(name, _)| name == SECURE_STORAGE_FOLDER_VARIABLE)
            .map(|(_, value)| value);
        assert_eq!(store, Some(own_store));
    }
}
