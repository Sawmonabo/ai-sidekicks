use std::io;

use sidekicks_contracts::daemon::service_status::{DaemonCannotStop, ServiceStatusFile};
use sidekicks_platforms::CAN_BIND_A_SOCKET_LISTENER;
use sidekicks_std::settle_all::SettleFailures;
use tokio_util::sync::CancellationToken;

use super::TestHome;
use crate::daemon::process::stop::{DaemonStopFailure, DaemonStopReason};

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_stop_leaves_its_refusal_for_the_next_status_read() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");

    std::fs::create_dir(process.stop_intent.path()).expect("a folder takes the file's place");

    let stopped = process.stop(DaemonStopReason::Stop).await;

    let failures = match stopped {
        Ok(()) => Vec::new(),
        Err(SettleFailures::One(failure)) => vec![failure],
        Err(SettleFailures::Many { failures, .. }) => failures,
    };
    assert!(
        failures
            .iter()
            .any(|failure| matches!(failure, DaemonStopFailure::StopIntent(_))),
        "{failures:?}"
    );
    assert_eq!(
        read_status(&home),
        Some(ServiceStatusFile::CannotStop(
            DaemonCannotStop::StopIntent {}
        ))
    );
}

// The status file `home`'s daemon wrote, `None` where there is none.
fn read_status(home: &TestHome) -> Option<ServiceStatusFile> {
    match std::fs::read(&home.run_folder.status_path) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).expect("the status file parses")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("the status file could not be read: {error}"),
    }
}
