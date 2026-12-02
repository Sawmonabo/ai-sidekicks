mod kept_stop;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use interprocess::local_socket::traits::tokio::Listener as _;
use sidekicks_platforms::{
    LeftoverSweep, Spawner, connect_unix_domain_socket, create_file_atomically, harness_test_name,
};
use tokio::io::AsyncReadExt as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::kept_records::retire_former_service;
use super::kept_records::stop::{KeptServicesStop, stop_kept_services};
use super::{StartFailure, compose_launch};
use crate::driver::child_records::UnrecordedChildren;
use crate::driver::codex::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::driver::codex::service::process::{
    CodexProcessLaunch, repin_lasting_codex_service, start_lasting_codex_service,
};
use crate::driver::codex::service::record::{LastingServiceRecord, LastingServiceRecordFile};
use crate::driver::codex::service::supervisor::test_service::{
    STAND_IN_CODEX, StandInReplies, TestCodexProgram, UnheardEvents, answer_as_codex_service,
    bind_test_listener, test_codex_service_dependencies, write_failing_codex,
};
use crate::driver::codex::service::supervisor::{CodexService, CodexServiceSocket};
use crate::runtime_binding::test_store::test_provider_account_id;

/// The survivor's stand-in: this test program, which holds a connection to the test's socket open
/// while it runs, so its end closes it.
const SURVIVOR_STAND_IN: &str = "a_survivor_that_waits";

/// The root's stand-in: this test program, which starts the survivor and ends at once.
const ROOT_STAND_IN: &str = "a_root_that_leaves_its_survivor";

/// Where the survivor connects, passed in its environment.
const SURVIVOR_SOCKET_NAME: &str = "SIDEKICKS_SURVIVOR_SOCKET";

/// How long the test waits on the survivor's start and on its end.
const SURVIVOR_WAIT: Duration = Duration::from_secs(10);

// Skips unless the retire test started it, so a run of every ignored test passes it by.
#[tokio::test]
#[ignore = "run only as the retire test's survivor"]
async fn a_survivor_that_waits() {
    let Ok(socket) = std::env::var(SURVIVOR_SOCKET_NAME) else {
        return;
    };
    let _connection = connect_unix_domain_socket(socket.as_ref())
        .await
        .expect("the survivor reaches the test");
    tokio::time::sleep(Duration::from_secs(60)).await;
}

// Skips unless the retire test started it. Leaves the survivor running past its own end, as a
// root whose helper outlived it.
#[tokio::test]
#[ignore = "run only as the retire test's root"]
async fn a_root_that_leaves_its_survivor() {
    if std::env::var_os(SURVIVOR_SOCKET_NAME).is_none() {
        return;
    }
    tokio::process::Command::new(std::env::current_exe().expect("the test program names itself"))
        .args(stand_in_arguments(SURVIVOR_STAND_IN))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the survivor starts");
}

// The arguments that run this test program as the stand-in test `name` alone.
fn stand_in_arguments(name: &str) -> Vec<String> {
    vec![
        "--exact".to_owned(),
        harness_test_name(module_path!(), name),
        "--include-ignored".to_owned(),
    ]
}

// Fails when a former service whose record no longer pins it is let go without ending the tree
// it left, here a helper that outlived its root, or with its record still kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_former_service_its_record_no_longer_pins_leaves_no_tree_running() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let socket = folder.path().join("survivor.sock");
    let Some(listener) = bind_test_listener(&socket) else {
        return;
    };
    let launch = CodexProcessLaunch {
        program: std::env::current_exe().expect("the test program names itself"),
        arguments: stand_in_arguments(ROOT_STAND_IN),
        environment: vec![(
            SURVIVOR_SOCKET_NAME.to_owned(),
            socket.display().to_string(),
        )],
        working_folder: folder.path().to_owned(),
    };
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let service =
        start_lasting_codex_service(&spawner, launch, None, &folder.path().join("codex.log"))
            .await
            .expect("the root starts");
    let mut survivor = tokio::time::timeout(SURVIVOR_WAIT, listener.accept())
        .await
        .expect("the survivor starts in time")
        .expect("the survivor connects");
    service
        .exited()
        .expect("the root is this test's child")
        .await
        .expect("the root's exit reads");
    let record = service.record().clone();
    let record_file = LastingServiceRecordFile::of_socket(folder.path(), folder.path(), &socket)
        .expect("the record file is named");
    let locked = Arc::new(record_file.lock().expect("the record is locked"));
    locked
        .write(&LastingServiceRecord::launched(
            record.clone(),
            socket.clone(),
            None,
        ))
        .expect("the record is written");
    let is_pinned = repin_lasting_codex_service(record.clone())
        .expect("the record re-pins")
        .is_some();

    let retired = retire_former_service(
        &locked,
        LastingServiceRecord::launched(record, socket.clone(), None),
    )
    .await;
    let mut rest = Vec::new();
    let survivor_end = tokio::time::timeout(SURVIVOR_WAIT, survivor.read_to_end(&mut rest)).await;
    let kept = locked.read().expect("the record reads");

    assert!(!is_pinned);
    assert!(retired.is_ok());
    assert!(
        matches!(survivor_end, Ok(Ok(0))),
        "the survivor still runs: {survivor_end:?}"
    );
    assert_eq!(kept, None);
}

// Killed by any service's launch left without the person's privacy choices, the capability read's
// on the daemon's own empty home among them, or carrying them before the switches the daemon sets,
// where an earlier switch loses.
#[tokio::test]
async fn every_launch_carries_the_person_s_privacy_choices_last() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let dependencies = test_codex_service_dependencies(
        folder.path(),
        Arc::new(TestCodexProgram {
            program: write_failing_codex(folder.path()),
            environment: Vec::new(),
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    let personal_home = dependencies.personal_home.clone();
    std::fs::create_dir(&personal_home).expect("the person's folder is made");
    std::fs::write(
        personal_home.join("config.toml"),
        "[analytics]\nenabled = false\n\n[feedback]\nenabled = false\n",
    )
    .expect("the person's configuration is written");
    let socket = folder.path().join("s.sock");
    let homes = [
        (
            CodexServiceHome {
                codex_home: folder.path().join("account"),
                kind: CodexHomeKind::Account(test_provider_account_id()),
            },
            CodexServiceKind::Account,
        ),
        (
            CodexServiceHome {
                codex_home: folder.path().join("capability-read"),
                kind: CodexHomeKind::CapabilityRead,
            },
            CodexServiceKind::Account,
        ),
        (
            CodexServiceHome {
                codex_home: personal_home,
                kind: CodexHomeKind::PersonalFolder,
            },
            CodexServiceKind::Terminal,
        ),
    ];

    let mut launched = Vec::new();
    for (home, kind) in homes {
        let service = CodexService::new(
            home,
            CodexServiceSocket {
                path: socket.clone(),
                home_socket: socket.clone(),
            },
            kind,
            Arc::clone(&dependencies),
            vec!["service.own=1".to_owned()],
        );
        let executable = dependencies
            .program
            .resolve(service.home())
            .await
            .expect("the test program resolves");
        let Ok((launch, _bearer)) = compose_launch(
            &service,
            &executable,
            service.launch_config_overrides(),
            &socket,
        )
        .await
        else {
            panic!("the launch was not composed");
        };
        launched.push(launch.arguments);
    }

    assert_eq!(launched.len(), 3);
    for arguments in &launched {
        assert!(
            arguments.ends_with(&[
                "-c".to_owned(),
                "service.own=1".to_owned(),
                "-c".to_owned(),
                "analytics.enabled=false".to_owned(),
                "-c".to_owned(),
                "feedback.enabled=false".to_owned(),
            ]),
            "{arguments:?}"
        );
    }
}

/// Every exporter off, as a command line carries them.
const EXPORTERS_OFF: [&str; 3] = [
    "otel.exporter=\"none\"",
    "otel.trace_exporter=\"none\"",
    "otel.metrics_exporter=\"none\"",
];
