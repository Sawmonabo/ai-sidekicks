//! A connection's tool calls' idle window, which the daemon keeps itself rather than rmcp: a call
//! goes without an answer for at most the window, each `notifications/progress` for its token
//! starting the window again, and the window stands still while any question the server asked on
//! the connection is open, then starts again in full once none is.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{ProgressNotificationParam, ProgressToken};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::client::dispatch::agent::ActiveStatus;

/// What moves or holds one connection's tool calls' idle window: progress on each call in
/// flight, by its token, and how many of the server's questions are open. It holds one entry per
/// tool call in flight on the connection.
pub(super) struct ToolCallActivity {
    progress: Mutex<HashMap<ProgressToken, (Arc<Notify>, Option<ActiveStatus>)>>,
    open_questions: watch::Sender<usize>,
}

/// A tool call's watch on the progress for its token, from before it waits until it ends.
pub(super) struct ProgressWatch<'activity> {
    activity: &'activity ToolCallActivity,
    token: ProgressToken,
    progressed: Arc<Notify>,
}

/// One of the server's questions while it is open, from the moment its request arrives.
pub(super) struct OpenQuestion<'activity> {
    activity: &'activity ToolCallActivity,
}

impl ToolCallActivity {
    /// A connection's activity with no call in flight and no question open.
    pub(super) fn new() -> Self {
        Self {
            progress: Mutex::new(HashMap::new()),
            open_questions: watch::Sender::new(0),
        }
    }

    /// Watches the progress the server reports for `token`, a call's, until the watch drops.
    pub(super) fn watch_progress(&self, token: ProgressToken) -> ProgressWatch<'_> {
        let progressed = Arc::new(Notify::new());
        lock(&self.progress).insert(
            token.clone(),
            (Arc::clone(&progressed), ActiveStatus::current()),
        );
        ProgressWatch {
            activity: self,
            token,
            progressed,
        }
    }

    /// Starts again the idle window of the call whose token is `token`, as its progress does.
    pub(super) fn progressed(&self, params: ProgressNotificationParam) {
        // Drop removes the route under this same lock. Finish publishing before
        // the request can leave its watch and clear the call's last line.
        let routes = lock(&self.progress);
        if let Some((progressed, status)) = routes.get(&params.progress_token) {
            progressed.notify_one();
            if let Some(status) = status {
                status.progress(params);
            }
        }
    }

    /// Holds every call's idle window still until the returned question closes.
    pub(super) fn open_question(&self) -> OpenQuestion<'_> {
        self.open_questions.send_modify(|open| *open += 1);
        OpenQuestion { activity: self }
    }

    /// Resolves once `watch`'s call has gone `idle_timeout` with no progress and no question open
    /// on the connection, the window starting again in full once the last open question closes.
    pub(super) async fn idle_out(&self, watch: &ProgressWatch<'_>, idle_timeout: Duration) {
        let mut questions = self.open_questions.subscribe();
        let mut deadline = Instant::now() + idle_timeout;
        loop {
            if *questions.borrow_and_update() > 0 {
                questions
                    .wait_for(|open| *open == 0)
                    .await
                    .expect("the connection's activity outlives its calls");
                deadline = Instant::now() + idle_timeout;
                continue;
            }
            let progressed = pin!(watch.progressed.notified());
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => return,
                () = progressed => deadline = Instant::now() + idle_timeout,
                changed = questions.changed() => {
                    changed.expect("the connection's activity outlives its calls");
                }
            }
        }
    }
}

impl Drop for ProgressWatch<'_> {
    fn drop(&mut self) {
        lock(&self.activity.progress).remove(&self.token);
    }
}

impl Drop for OpenQuestion<'_> {
    fn drop(&mut self) {
        self.activity.open_questions.send_modify(|open| *open -= 1);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::time::{Duration, sleep};

    use crate::client::requests::STDIO_TOOL_CALL_IDLE_TIMEOUT;
    use crate::client::tasks::{McpTaskContact, McpToolCallEnd};
    use crate::client::test_server::{
        CountingSink, Reply, Responder, board_accepted, board_answer, board_form,
        call_tool_as_dispatched, contact, method_not_found, open_test_server, test_client,
        text_result, track_call,
    };

    /// A 2025-11-25 server with no tasks, the stdio window's, whose `tools/call` is `call`.
    fn plain_v1_server(call: fn() -> Reply) -> Responder {
        Box::new(move |method, _params| match method {
            "initialize" => Reply::Answer(json!({ "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "tracker", "version": "1.0.0" },
            } })),
            "tools/call" => call(),
            _ => method_not_found(),
        })
    }

    // A question the person holds past the idle window keeps its call waiting, with no cancel and
    // the contact untouched, until the answer ends it. Mutations: send the call with rmcp's idle
    // timeout; leave out the open question's guard in `create_elicitation`; write `Lost` on a
    // plain call.
    #[tokio::test(start_paused = true)]
    async fn a_question_held_past_the_idle_window_never_cancels_its_call() {
        let (client, card) = test_client();
        let (connection, server) = open_test_server(
            &client,
            plain_v1_server(|| Reply::AskFirst {
                request: json!({ "method": "elicitation/create", "params": board_form() }),
                then: json!({ "result": text_result("tracked") }),
            }),
        )
        .await;
        let sink = CountingSink::new(&server);
        let contact = contact();
        let call = call_tool_as_dispatched(&connection, track_call(), &sink, &contact);
        tokio::pin!(call);

        tokio::select! {
            _ = &mut call => panic!("the call ended while its question was open"),
            () = sleep(STDIO_TOOL_CALL_IDLE_TIMEOUT + Duration::from_mins(1)) => {}
        }

        assert_eq!(server.requests("notifications/cancelled"), Vec::new());
        assert_eq!(*contact.borrow(), McpTaskContact::Reached);
        let (end, _question) = tokio::join!(&mut call, card.answer_open(board_answer()));
        assert!(matches!(
            end.expect("the call ends"),
            McpToolCallEnd::Answered { .. }
        ));
        let answer = server.answer_to("server-1").expect("the client answered");
        assert_eq!(answer["result"], board_accepted());
    }
}
