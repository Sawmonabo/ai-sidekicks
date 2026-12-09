use std::sync::Arc;

use sidekicks_platforms::{CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET};
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::stand_in::{
    CRASH_WAIT, another_daemon, is_running, send_signal, stand_in_services, this_daemon,
    wait_until_gone,
};

// Fails when a crash restart of the home's service reads every record kept for the folder, which
// takes another running service the home's link names as its own process and stops it with its
// own stop, rather than joining it through the folder's socket with no process of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_restart_of_the_home_s_service_never_takes_another_service_s_process() {
    if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let mut services = stand_in_services(|program| Arc::new(program));
    let startup_timeout = services.dependencies.startup_timeout;
    let daemon = this_daemon(&services);
    let home_service = daemon
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    home_service
        .ensure_started(startup_timeout)
        .await
        .expect("the home's service starts");
    let home_process = home_service.process_id().expect("it runs a process");
    // Another daemon on the folder joins it and moves the home's link to a second of its own.
    let other_daemon = another_daemon(&services);
    let joined = other_daemon
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    joined
        .ensure_started(startup_timeout)
        .await
        .expect("the other daemon joins the home's service");
    let second = other_daemon
        .replace(&joined)
        .await
        .expect("the second starts");
    let second_process = second.process_id().expect("the second runs a process");
    other_daemon
        .shutdown(DaemonStopIntent::Restart, daemon_stop_deadline())
        .await;

    let is_home_killed = send_signal(home_process, "-KILL");
    let recovery_heard = tokio::time::timeout(CRASH_WAIT, services.recoveries.recv()).await;
    let recovered_process = home_service.process_id();
    let is_second_running = is_running(second_process);
    daemon
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;
    let is_second_stopped = wait_until_gone(second_process).await;

    assert!(is_home_killed);
    assert!(
        matches!(recovery_heard, Ok(Some(()))),
        "the restart was not heard"
    );
    assert_eq!(recovered_process, None);
    assert!(
        is_second_running,
        "the crash restart stopped another service's process as its own"
    );
    assert!(
        is_second_stopped,
        "the stop left running a service another daemon's record keeps"
    );
}
