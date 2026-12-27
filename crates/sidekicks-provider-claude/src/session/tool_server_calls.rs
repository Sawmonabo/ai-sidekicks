//! The messages Claude Code sends the session's in-process tool servers as `mcp_message`
//! requests: each is handed to its server on a task of its own and answered in band once the
//! server replies, so a failed or unknown server fails only that message; a withdrawn call is
//! canceled and never answered. The servers' own messages go back as outbound `mcp_message`
//! requests.

use std::collections::HashMap;
/// The member of a tool call's metadata naming the tool use in Claude Code's stream.
pub(crate) const CLAUDE_TOOL_USE_ID_META_KEY: &str = "claudecode/toolUseId";
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessOpening, InProcessToolServerError, InProcessToolServerOutbound,
    SpawnInProcessToolServers, compose_in_band_reply,
};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::hooks::callbacks::answer_claude_request;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::inbound::{
    ClaudeInboundRequestId, ClaudeMcpMessage, ClaudeMcpMessageAnswer,
};

/// One process's in-process tool-server calls still running, by the request id each answers.
#[derive(Clone, Default)]
pub(crate) struct ClaudeToolServerCalls {
    running: Arc<Mutex<HashMap<String, ServerCall>>>,
}

struct ServerCall {
    task: AbortHandle,
    withdrawal: CancellationToken,
}

impl ServerCall {
    fn withdraw(&self) {
        self.withdrawal.cancel();
        self.task.abort();
    }
}

/// Who one call is for, and the channel its answer goes back on.
#[derive(Clone)]
pub(crate) struct ClaudeToolServerCallContext {
    /// The session the call came from.
    pub(crate) session_id: SessionId,
    /// The account the process runs on, named if the answer cannot be written.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The process the call came from.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// The servers the process's spawn opened; without them every server is unknown, as
    /// `initialize` named none.
    pub(crate) servers: Option<Arc<dyn SpawnInProcessToolServers>>,
    /// The call's opening at receipt. Queuing never extends its life.
    pub(crate) opening: Option<McpBindingLifetime>,
}

// A server's own messages, sent to Claude Code as outbound `mcp_message` requests.
struct ClaudeToolServerOutbound {
    channel: Arc<dyn ClaudeProcessChannel>,
}

impl ClaudeToolServerCalls {
    /// Hands `message`, the `mcp_message` request `request_id`, to its server on a task of its
    /// own, and answers it in band with the server's reply once it comes.
    pub(crate) fn start(
        &self,
        context: ClaudeToolServerCallContext,
        request_id: ClaudeInboundRequestId,
        message: ClaudeMcpMessage,
    ) {
        let calls = self.clone();
        let wire = request_id.wire.clone();
        // The entry is written under the same lock the task's removal takes, so a call that ends
        // at once never leaves its handle behind.
        let mut running = self.lock();
        let withdrawal = message.withdrawal.clone();
        let task = tokio::spawn(async move {
            let reply = tokio::select! {
                biased;
                () = request_id.withdrawn.cancelled() => None,
                reply = call_server(&context, message, request_id.withdrawn.child_token()) => Some(reply),
            };
            {
                let mut running = calls.lock();
                if running
                    .get(&request_id.wire)
                    .is_some_and(|call| call.task.id() == tokio::task::id())
                {
                    running.remove(&request_id.wire);
                }
            }
            let Some(reply) = reply else {
                return;
            };
            let answer = ClaudeMcpMessageAnswer {
                mcp_response: reply,
            };
            answer_claude_request(
                &*context.channel,
                &context.session_id,
                &context.provider_account_id,
                request_id,
                &answer,
            )
            .await;
        });
        if let Some(previous) = running.insert(
            wire,
            ServerCall {
                task: task.abort_handle(),
                withdrawal,
            },
        ) {
            previous.withdraw();
        }
    }

    /// Cancels the running call `request_id`, which Claude Code withdrew, and writes no answer
    /// for it; answers whether one was running.
    pub(crate) fn cancel(&self, request_id: &str) -> bool {
        self.lock()
            .remove(request_id)
            .inspect(ServerCall::withdraw)
            .is_some()
    }

    /// Cancels every running call, as the process exited.
    pub(crate) fn cancel_all(&self) {
        for (_, call) in self.lock().drain() {
            call.task.abort();
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, ServerCall>> {
        self.running
            .lock()
            .expect("the calls' lock is never held across a panic")
    }
}

// The reply to one message, in band whatever became of it.
async fn call_server(
    context: &ClaudeToolServerCallContext,
    message: ClaudeMcpMessage,
    disconnected: CancellationToken,
) -> Box<RawValue> {
    // A message that names no server, or carries none, is answered as one to a server the
    // session lacks, echoing the message's id where it has one.
    let unnamed = || InProcessToolServerError::ServerNotFound {
        server_name: String::new(),
    };
    let Some(sent) = message.message else {
        return compose_in_band_reply(None, Err(unnamed()));
    };
    let Some(server_name) = message.server_name else {
        return compose_in_band_reply(Some(&sent), Err(unnamed()));
    };
    let handled = match &context.servers {
        Some(servers) => {
            let outbound = Arc::new(ClaudeToolServerOutbound {
                channel: Arc::clone(&context.channel),
            });
            servers
                .handle(
                    server_name,
                    sent.clone(),
                    Some(InProcessOpening {
                        binding: context.opening.clone(),
                        withdrawal: message.withdrawal,
                        disconnected,
                    }),
                    outbound,
                )
                .await
        }
        None => Err(InProcessToolServerError::ServerNotFound { server_name }),
    };
    compose_in_band_reply(Some(&sent), handled)
}

impl InProcessToolServerOutbound for ClaudeToolServerOutbound {
    fn send(
        &self,
        server_name: String,
        message: Box<RawValue>,
    ) -> BoxFuture<'_, Result<(), InProcessToolServerError>> {
        self.channel
            .send_control_request(ClaudeControlRequest::McpMessage {
                server_name,
                message,
            })
            .map(|sent| {
                sent.map(drop)
                    .map_err(|error| InProcessToolServerError::Failed(Box::new(error)))
            })
            .boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use serde_json::value::RawValue;
    use sidekicks_provider::driver::test_registry::fixed_session_id;
    use sidekicks_provider::port::in_process_tool_servers::{
        InProcessToolServerError, InProcessToolServerOutbound, SpawnInProcessToolServers,
    };
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

    use super::{ClaudeToolServerCallContext, ClaudeToolServerCalls};
    use crate::session::transport::channel::MockClaudeProcessChannel;
    use crate::session::transport::inbound::{ClaudeInboundRequestId, ClaudeMcpMessage};
    use crate::session::transport::user_message::ClaudeWriteAttempt;

    type Answers = Arc<Mutex<Vec<(String, String)>>>;

    // A server that answers each message with `reply`, keeping what it was handed; with no reply
    // it never answers, and records when its call is dropped.
    struct Server {
        reply: Option<&'static str>,
        handed: Arc<Mutex<Vec<(String, String)>>>,
        dropped: Arc<Mutex<bool>>,
    }

    struct DropMark(Arc<Mutex<bool>>);

    impl Drop for DropMark {
        fn drop(&mut self) {
            *self
                .0
                .lock()
                .expect("the test's lock is never held across a panic") = true;
        }
    }

    impl SpawnInProcessToolServers for Server {
        fn refresh_browser_tools(&self) {}
        fn front(
            &self,
            _servers: Vec<sidekicks_provider::port::tool_server_route::FrontedServer>,
        ) -> BoxFuture<
            '_,
            Result<(), sidekicks_provider::port::in_process_tool_servers::ToolServerSecretError>,
        > {
            async { Ok(()) }.boxed()
        }
        fn connection(
            &self,
            _name: &str,
        ) -> Option<Arc<dyn sidekicks_provider::port::tool_server_route::FrontedConnection>>
        {
            None
        }
        fn server_names(&self) -> Vec<String> {
            vec!["sidekicks".to_owned()]
        }

        fn handle(
            &self,
            server_name: String,
            message: Box<RawValue>,
            _opening: Option<sidekicks_provider::port::in_process_tool_servers::InProcessOpening>,
            _outbound: Arc<dyn InProcessToolServerOutbound>,
        ) -> BoxFuture<'static, Result<Option<Box<RawValue>>, InProcessToolServerError>> {
            if server_name != "sidekicks" {
                return async move { Err(InProcessToolServerError::ServerNotFound { server_name }) }
                    .boxed();
            }
            self.handed
                .lock()
                .expect("the test's lock is never held across a panic")
                .push((server_name, message.get().to_owned()));
            let reply = self.reply;
            let mark = DropMark(Arc::clone(&self.dropped));
            async move {
                let _mark = mark;
                match reply {
                    Some(reply) => Ok(Some(
                        RawValue::from_string(reply.to_owned()).expect("the reply is JSON"),
                    )),
                    None => std::future::pending().await,
                }
            }
            .boxed()
        }
    }

    fn server(reply: Option<&'static str>) -> Arc<Server> {
        Arc::new(Server {
            reply,
            handed: Arc::default(),
            dropped: Arc::default(),
        })
    }

    fn context(
        answers: &Answers,
        servers: Option<Arc<dyn SpawnInProcessToolServers>>,
    ) -> ClaudeToolServerCallContext {
        let mut channel = MockClaudeProcessChannel::new();
        let sink = Arc::clone(answers);
        channel
            .expect_answer_inbound_request()
            .returning(move |request_id, answer| {
                sink.lock()
                    .expect("the test's lock is never held across a panic")
                    .push((
                        request_id.wire,
                        answer.expect("a successful reply").get().to_owned(),
                    ));
                async { ClaudeWriteAttempt::Written }.boxed()
            });
        ClaudeToolServerCallContext {
            session_id: fixed_session_id(),
            provider_account_id: test_provider_account_id(),
            channel: Arc::new(channel),
            servers,
            opening: None,
        }
    }

    fn message(server_name: &str, message: &str) -> ClaudeMcpMessage {
        serde_json::from_str(&format!(
            r#"{{"server_name":"{server_name}","message":{message}}}"#
        ))
        .expect("the request's members read")
    }

    async fn settle_tasks() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    // Killed by answering a withdrawn call when its server replies late, and by leaving the
    // server's call running after the withdrawal.
    #[tokio::test(start_paused = true)]
    async fn a_withdrawn_call_is_canceled_and_never_answered() {
        let answers = Answers::default();
        let server = server(None);
        let calls = ClaudeToolServerCalls::default();
        calls.start(
            context(
                &answers,
                Some(Arc::clone(&server) as Arc<dyn SpawnInProcessToolServers>),
            ),
            ClaudeInboundRequestId::new("4".to_owned()),
            message(
                "sidekicks",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call"}"#,
            ),
        );
        settle_tasks().await;
        assert!(calls.cancel("4"), "the call was running");
        tokio::time::sleep(Duration::from_secs(60)).await;
        settle_tasks().await;
        assert!(
            *server
                .dropped
                .lock()
                .expect("the test's lock is never held across a panic")
        );
        assert!(
            answers
                .lock()
                .expect("the test's lock is never held across a panic")
                .is_empty()
        );
        assert!(!calls.cancel("4"), "a canceled call is gone");
    }
}
