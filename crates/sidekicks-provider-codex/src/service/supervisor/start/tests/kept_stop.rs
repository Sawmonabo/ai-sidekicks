//! The stop of the lasting services the records keep: the erase's, and the daemon's, which leaves
//! a live service's record, a launch's and a join's under way among them, to its supervisor.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::{
    CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, CAN_SIGNAL_A_STOP, POSIX_SHELL, ProcessRecord,
    pin_child_process, shell_line_command, short_socket_folder,
};
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::service_log::RunningServiceLog;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio::io::AsyncReadExt as _;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::process::{CodexProcessLaunch, repin_lasting_codex_service};
use crate::service::record::{LastingServiceRecord, LastingServiceRecordFile, LockedServiceRecord};
use crate::service::supervisor::own_record::{
    PublishedRecordFile, retire_own_record, socket_record_file,
};
use crate::service::supervisor::start::kept_records::lock_record;
use crate::service::supervisor::start::kept_records::stop::{KeptServicesStop, stop_kept_services};
use crate::service::supervisor::start::lasting_launch::{
    LaunchedLastingService, launch_lasting_service, name_lasting_log_file,
};
use crate::service::supervisor::start::take_start_lock;
use crate::service::supervisor::start::terminal::launch_terminal_service;
use crate::service::supervisor::start::{StartFailure, compose_launch};
use crate::service::supervisor::test_service::{
    APP_SERVER_STAND_IN, CODEX_HOME_NAME, CodexServiceScript, TestCodexProgram, UnheardEvents,
    test_codex_service_dependencies, write_codex_service_script,
};
use crate::service::supervisor::{CodexService, CodexServiceSocket};
use crate::service::telemetry_switches::CodexLaunchTelemetry;

// A terminal service on `home_socket` under `folder`, set to launch beside it on a socket of its
// own. The launched process owns the listener. The home's record keeps another stand-in
// alive as a former start left it.
struct BesideLaunch {
    service: Arc<CodexService>,
    // Taken by the one launch the set-up is for.
    process_launch: Option<(CodexProcessLaunch, Option<CodexLaunchTelemetry>)>,
    executable: ResolvedProviderExecutable,
    log_file: RunningServiceLog,
    own_socket: PathBuf,
    _script: CodexServiceScript,
    data_folder: PathBuf,
    home_record: LastingServiceRecordFile,
    beside_record: LastingServiceRecordFile,
    _home_service: tokio::process::Child,
}

// Sets up a launch beside the home's under `folder`; `None` where the system binds no listener.
async fn prepare_beside_launch(folder: &Path, home_socket: PathBuf) -> Option<BesideLaunch> {
    let own_socket = folder.join("own.sock");
    if !CAN_BIND_A_SOCKET_LISTENER {
        return None;
    }
    let script = write_codex_service_script(folder, APP_SERVER_STAND_IN, None);
    let dependencies = test_codex_service_dependencies(
        folder,
        Arc::new(TestCodexProgram {
            program: script.path().to_owned(),
            environment: vec![
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                (CODEX_HOME_NAME.to_owned(), folder.display().to_string()),
            ],
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    let data_folder = dependencies.data_folder.clone();
    let codex_home = dependencies.personal_home.current();
    std::fs::create_dir(&codex_home).expect("the person's folder is made");
    let service = CodexService::new(
        CodexServiceHome {
            codex_home: codex_home.clone(),
            kind: CodexHomeKind::PersonalFolder,
        },
        CodexServiceSocket {
            path: home_socket.clone(),
            home_socket: home_socket.clone(),
        },
        CodexServiceKind::Terminal,
        Arc::clone(&dependencies),
        Vec::new(),
    );
    let executable = dependencies
        .program
        .resolve(service.home())
        .await
        .expect("the test program resolves");
    let Ok(process_launch) = compose_launch(
        &service,
        &executable,
        service.launch_config_overrides(),
        &own_socket,
    )
    .await
    else {
        panic!("the launch was not composed");
    };
    let log_file = name_lasting_log_file(&service)
        .await
        .unwrap_or_else(|failure| panic!("the log is named: {:?}", failure.error));
    // A running service in it, so a stop finds the folder before the launch writes its record.
    let home_record = socket_record_file(&service, service.socket_path())
        .await
        .expect("the home's record file is named");
    let (home_service, original) =
        spawn_recorded_stand_in(&home_record, &home_socket, "echo; exec sleep 60").await;
    let _earlier =
        PublishedRecordFile::publish(&service, home_record.clone(), &original).hand_back();
    let beside_record = socket_record_file(&service, &own_socket)
        .await
        .expect("the record file is named");
    Some(BesideLaunch {
        service,
        process_launch: Some(process_launch),
        executable,
        log_file,
        own_socket,
        _script: script,
        data_folder,
        home_record,
        beside_record,
        _home_service: home_service,
    })
}

// Launches `beside` under `locked`, stood down by `cancel`, on a task of its own.
fn spawn_beside_launch(
    beside: &mut BesideLaunch,
    locked: &Arc<LockedServiceRecord>,
    cancel: &CancellationToken,
) -> JoinHandle<Result<LaunchedLastingService, StartFailure>> {
    let (service, locked, cancel) = (
        Arc::clone(&beside.service),
        Arc::clone(locked),
        cancel.clone(),
    );
    let (log_file, own_socket) = (beside.log_file.clone(), beside.own_socket.clone());
    let process_launch = beside
        .process_launch
        .take()
        .expect("the set-up is for one launch");
    tokio::spawn(async move {
        launch_lasting_service(
            &service,
            1,
            &cancel,
            process_launch,
            &log_file,
            &locked,
            &own_socket,
        )
        .await
    })
}

// Ends every stand-in a record under `data_folder` keeps, which outlives the test otherwise.
async fn end_recorded_stand_ins(data_folder: PathBuf) {
    stop_kept_services(
        data_folder,
        KeptServicesStop::DaemonStop {
            deadline: Instant::now() + Duration::from_secs(5),
        },
        &[],
    )
    .await;
}

// Fails when a launch on a socket of its own beside the home's, as a terminal service launches
// beside a draining one, publishes its record after a daemon stop began and before the stop takes
// the folder's lock, which the start holds across its launch, and the kept stop then ends it and
// removes its record. Killed by dropping the launch's publish of its record file and by reading
// the live records before the folder's lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_stop_leaves_a_launch_beside_published_after_it_began_to_its_supervisor() {
    if !CAN_SIGNAL_A_STOP {
        return;
    }
    let folder = short_socket_folder().expect("a scratch folder is made");
    let Some(mut beside) =
        prepare_beside_launch(folder.path(), folder.path().join("home.sock")).await
    else {
        return;
    };
    let locked = lock_record(beside.beside_record.clone())
        .await
        .unwrap_or_else(|failure| panic!("the record locks: {:?}", failure.error));
    let stopping = tokio::spawn({
        let (data_folder, service) = (beside.data_folder.clone(), Arc::clone(&beside.service));
        async move {
            stop_kept_services(
                data_folder,
                KeptServicesStop::DaemonStop {
                    deadline: Instant::now() + Duration::from_secs(10),
                },
                &[service],
            )
            .await
        }
    });
    // Lets the stop list the folder and wait on its lock before the launch publishes.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let launching = spawn_beside_launch(&mut beside, &locked, &CancellationToken::new());
    let launched = timeout(Duration::from_secs(10), launching)
        .await
        .expect("the launch ends")
        .expect("the launch's task ends");

    drop(locked);
    let failures = timeout(Duration::from_secs(15), stopping)
        .await
        .expect("the stop ends")
        .expect("the stop's task ends");
    let kept = beside
        .beside_record
        .lock()
        .and_then(|locked| locked.read())
        .expect("the record reads");
    let is_running = kept.as_ref().is_some_and(|record| {
        repin_lasting_codex_service(record.process.clone())
            .expect("the process table reads")
            .is_some()
    });
    let is_launched = launched.is_ok();
    drop(launched);
    end_recorded_stand_ins(beside.data_folder).await;

    assert!(
        is_launched,
        "the launch failed on a socket answered as Codex"
    );
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        kept.is_some(),
        "the kept stop removed a launch's record published under the start's hold"
    );
    assert!(
        is_running,
        "the kept stop ended a launch published under the start's hold"
    );
}

// Fails when a start that fails after its launch succeeded, here on the move of the home's link
// onto the service launched beside, leaves the launched record named the service's once its
// teardown stopped that process, so the service's retire acts on the removed record in place of
// the home socket's. Killed by handing the failure back without the name before the launch's.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_failing_after_its_launch_leaves_the_retire_to_the_home_socket_s_record() {
    if !CAN_SIGNAL_A_STOP || !CAN_LINK_A_SOCKET {
        return;
    }
    let folder = short_socket_folder().expect("a scratch folder is made");
    // The home's socket in a folder that is not there, so the move of its link fails.
    let home_socket = folder.path().join("gone").join("home.sock");
    let Some(beside) = prepare_beside_launch(folder.path(), home_socket).await else {
        return;
    };
    let locked = lock_record(beside.beside_record.clone())
        .await
        .unwrap_or_else(|failure| panic!("the record locks: {:?}", failure.error));
    let start_lock = take_start_lock(&beside.service.home().codex_home, Duration::from_secs(10))
        .await
        .unwrap_or_else(|failure| panic!("Codex's start lock is taken: {:?}", failure.error));
    let cancel = CancellationToken::new();
    let started = launch_terminal_service(
        &beside.service,
        1,
        &cancel,
        &beside.executable,
        start_lock,
        &locked,
        &beside.own_socket,
    )
    .await;
    let Err(failure) = started else {
        panic!("the start moved the home's link into a folder that is not there");
    };
    let answered = crate::service::supervisor::start::kept_records::on_record(
        &locked,
        LockedServiceRecord::read,
    )
    .await
    .expect("the beside record reads")
    .is_some_and(|record| record.physical_socket.is_some());
    drop(locked);

    // The teardown: the launched process retired under its own record's name, then the name before
    // it put back.
    retire_own_record(&beside.service)
        .await
        .expect("the launched process is retired");
    if let Some(earlier_record_file) = failure.earlier_record_file {
        earlier_record_file.restore(&beside.service);
    }
    // The service's own retire, once nothing starts it again.
    retire_own_record(&beside.service)
        .await
        .expect("the service's record is retired");
    let read_record = |file: &LastingServiceRecordFile| {
        file.lock()
            .and_then(|locked| locked.read())
            .expect("the record reads")
    };
    let (home_kept, beside_kept) = (
        read_record(&beside.home_record),
        read_record(&beside.beside_record),
    );
    end_recorded_stand_ins(beside.data_folder).await;

    assert!(answered, "the beside service never answered the launch");
    assert_eq!(beside_kept, None, "the teardown left the launched record");
    assert_eq!(
        home_kept, None,
        "the retire acted on the removed record in place of the home socket's"
    );
}

// A shell stand-in running `script`, which writes one byte once it is ready, recorded in
// `record_file` as the lasting service on `socket`.
async fn spawn_recorded_stand_in(
    record_file: &LastingServiceRecordFile,
    socket: &Path,
    script: &str,
) -> (tokio::process::Child, ProcessRecord) {
    let mut child = shell_line_command(Path::new(POSIX_SHELL), script)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the stand-in starts");
    // Its first byte says the script's set-up ran, so a stop's signal cannot race it.
    let mut ready = [0_u8];
    child
        .stdout
        .take()
        .expect("the stand-in's output is piped")
        .read_exact(&mut ready)
        .await
        .expect("the stand-in is ready");
    let process = pin_child_process(child.id().expect("the stand-in runs"))
        .expect("the stand-in pins")
        .record()
        .expect("the record reads")
        .expect("the stand-in runs");
    let file = record_file.clone();
    let launched = LastingServiceRecord::launched(process.clone(), socket.to_owned(), None);
    tokio::task::spawn_blocking(move || file.lock()?.write(&launched))
        .await
        .expect("the record task completes")
        .expect("the record is written");
    (child, process)
}
