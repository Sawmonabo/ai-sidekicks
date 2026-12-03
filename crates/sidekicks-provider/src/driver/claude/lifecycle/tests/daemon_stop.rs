//! The daemon's stop of Claude Code's sessions: every slot closing before any process ends, the
//! surviving background tasks stopped under a person's Stop, a bring-up waited out, each run left
//! for the stop's own settle, and the whole stop ended by its deadline.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::held_calls::{holding_session, keep_record, stopped_tasks};
use crate::driver::claude::session::scripted::channel::ScriptedChannel;
use crate::driver::claude::session::scripted::driver::ScriptedDriver;
use crate::driver::contract::ProviderDriver;
use crate::driver::daemon_stop::DaemonStopIntent;
// Fails when a survivor's stop that Claude Code never answers holds the daemon's stop past its
// deadline. Mutation: the survivors' stop given the person's close deadline, 2 s from now, in
// place of the stop's own, which ends the stop past the second this allows.
#[tokio::test]
async fn a_daemon_stop_with_an_unanswered_task_stop_ends_by_its_deadline() {
    let fixture = ScriptedDriver::new();
    let channel = Arc::new(ScriptedChannel::default());
    let (session_id, ..) = holding_session(&fixture, &channel, &[("call-A", "task-A")]).await;
    keep_record(&fixture, session_id, "call-A", "task-A");
    // Held for the whole test, so the stop is never answered.
    let _unanswered = channel.hold_next_control("stop_task");
    let deadline = Instant::now() + Duration::from_millis(300);

    fixture
        .driver
        .shutdown(DaemonStopIntent::Stop, deadline)
        .await;

    assert!(
        Instant::now() <= deadline + Duration::from_secs(1),
        "the stop ends by its deadline"
    );
    assert_eq!(stopped_tasks(&channel), ["task-A"]);
}
