use std::sync::Arc;

use crate::driver::codex::session::test_fixture::status_sink::{
    CountingStatusSink, mcp_server_startup,
};
use crate::driver::codex::session::test_fixture::{TEST_THREAD, TestCodexSession};

// The other conversation is one the session moved off while a command of it runs, which the
// router still routes as the session's own. Killed by reporting a startup by its method alone,
// or by its route alone: the left conversation's server would reach the sink.
#[tokio::test(start_paused = true)]
async fn only_a_startup_on_the_sessions_own_conversation_reaches_its_status_sink() {
    let mut session = TestCodexSession::start().await;
    let sink = Arc::new(CountingStatusSink::default());
    session.task.record.on_mcp_server_status = Some(Arc::clone(&sink) as _);
    session
        .task
        .routing
        .hold_thread("thread-left".to_owned(), true);

    session
        .task
        .handle(mcp_server_startup("thread-left", "left", "ready", None))
        .await;
    session
        .task
        .handle(mcp_server_startup(TEST_THREAD, "github", "ready", None))
        .await;

    let reported = sink.reported();
    let names: Vec<&str> = reported
        .iter()
        .map(|emission| emission.server_name.as_str())
        .collect();
    assert_eq!(names, ["github"]);
}
