use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;

use super::DaemonStopReason::{self, Erase, Restart, Stop};
use crate::daemon::process::database::DatabaseFileOpenError;
use crate::daemon::process::start::error::DaemonStartError;
use crate::daemon::start_stopped_error::DaemonStartStoppedError;

#[test]
fn a_persons_stop_replaces_a_restart_but_an_erase_keeps_its_place() {
    let mut asked = None;
    assert!(DaemonStopReason::join_ask(&mut asked, Restart));
    assert!(!DaemonStopReason::join_ask(&mut asked, Erase));
    assert_eq!(asked, Some(Restart));
    assert!(DaemonStopReason::join_ask(&mut asked, Stop));
    assert!(!DaemonStopReason::join_ask(&mut asked, Restart));
    assert_eq!(asked, Some(Stop));

    let mut erasing = None;
    assert!(DaemonStopReason::join_ask(&mut erasing, Erase));
    assert!(!DaemonStopReason::join_ask(&mut erasing, Stop));
    assert_eq!(erasing, Some(Erase));
    assert_eq!(Erase.driver_intent(), DaemonStopIntent::Stop);
}

#[test]
fn a_failed_start_restarts_drivers_unless_the_person_stopped_its_repair() {
    let stopped_repair = DaemonStartError::DatabaseFile(DatabaseFileOpenError::Stopped(Stop));
    let stopped_start = DaemonStartError::Stopped(DaemonStartStoppedError {
        step: "binding the socket",
    });
    let repair_reason = DaemonStopReason::of_failed_start(&stopped_repair);
    let start_reason = DaemonStopReason::of_failed_start(&stopped_start);

    assert_eq!(repair_reason, Stop);
    assert_eq!(repair_reason.driver_intent(), DaemonStopIntent::Stop);
    assert_eq!(start_reason, Restart);
    assert_eq!(start_reason.driver_intent(), DaemonStopIntent::Restart);
}
