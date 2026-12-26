use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::{Spawner, this_process};
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::command::waiting_checks::SystemInputWaitReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::endpoint::RelayEndpoint;
use super::executor::{CodexExecutor, RelayConnectionId};
use super::session_environments::{SessionEnvironment, SessionEnvironmentKind};
use super::{CodexExecRelay, CodexExecRelayDependencies, CodexThreadSessions, RelayedThread};

mod acts;
mod connections;
mod environments;
mod executor_end;
mod file_handles;
mod http_requests;
mod missing_watches;
mod processes;
mod start_hold;
mod starts;
mod write_hold;

/// How long a client attached to the executor waits for each line the relay owes it.
const LINE_WAIT: Duration = Duration::from_secs(5);

const THREAD: &str = "thread-1";
const COPY_THREAD: &str = "thread-copy";
const CALL: &str = "call-1";
const EXECUTOR_PROCESS: &str = "7-0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5d";

// How long a test waits for any one message on a client's socket.
const SOCKET_READ_WAIT: Duration = Duration::from_secs(5);

// How long a connection is watched for a message it must not receive.
const QUIET_WAIT: Duration = Duration::from_millis(100);

// A client's end of a connection to the relay.
type ClientSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

// The executor's far side: the lines the relay wrote to it, and its output the test writes.
struct FakeExecutor {
    sent: Lines<BufReader<DuplexStream>>,
    output: DuplexStream,
}

// A relay listening over a fake executor, and what a client needs to reach it.
struct ListeningRelay {
    relay: Arc<CodexExecRelay>,
    fake: FakeExecutor,
    url: String,
    // The authorization header that presents the relay's token.
    presented: String,
}

impl CodexExecRelay {
    /// Records the environments a scripted service already added for a live session.
    pub(crate) fn record_test_environments(&self, session_id: SessionId) {
        let mut environments = lock(&self.session_environments);
        for kind in [
            super::SessionEnvironmentKind::Conversation,
            super::SessionEnvironmentKind::Copy,
        ] {
            environments
                .entry(SessionEnvironment { session_id, kind })
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new_with(Some(()))));
        }
    }
}

impl FakeExecutor {
    async fn next_sent(&mut self) -> Value {
        let line = self
            .sent
            .next_line()
            .await
            .expect("the executor's input reads")
            .expect("the relay wrote a line");
        serde_json::from_str(&line).expect("the relay writes JSON")
    }

    async fn write(&mut self, message: &Value) {
        let line = format!("{message}\n");
        self.output
            .write_all(line.as_bytes())
            .await
            .expect("the executor's output takes the line");
    }
}

// A connection to a fake executor, initialized as the relay initializes a real one.
async fn initialized_executor() -> (Arc<CodexExecutor>, FakeExecutor) {
    let (input, sent) = tokio::io::duplex(1 << 16);
    let (output, read) = tokio::io::duplex(1 << 16);
    let executor = CodexExecutor::over(
        read,
        input,
        Some(super::executor::ExecutorProcess::Local(this_process())),
    );
    let mut fake = FakeExecutor {
        sent: BufReader::new(sent).lines(),
        output,
    };
    let answering = async {
        let initialize = fake.next_sent().await;
        assert_eq!(initialize["method"], "initialize");
        fake.write(&json!({ "id": initialize["id"], "result": { "sessionId": "executor-1" } }))
            .await;
        assert_eq!(fake.next_sent().await["method"], "initialized");
    };
    let (initialized, ()) = tokio::join!(executor.initialize(), answering);
    initialized.expect("the executor initializes");
    (executor, fake)
}

// A relay whose conversation `THREAD` and side question's copy `COPY_THREAD` belong to
// `session_id`, its running commands not registered, so no start is wrapped.
fn relay_for(session_id: SessionId, folder: &Path) -> Arc<CodexExecRelay> {
    relay_reporting_to(folder, None, session_threads(session_id))
}

// `THREAD` and the side question's copy `COPY_THREAD`, both `session_id`'s.
fn session_threads(session_id: SessionId) -> CodexThreadSessions {
    Arc::new(move |thread_id: &str, _| {
        [THREAD, COPY_THREAD]
            .contains(&thread_id)
            .then_some(RelayedThread {
                session_id,
                executing_run_id: None,
                kind: if thread_id == COPY_THREAD {
                    SessionEnvironmentKind::Copy
                } else {
                    SessionEnvironmentKind::Conversation
                },
            })
    })
}

// A relay in `folder` whose conversations `thread_sessions` reads, its running commands `sets`
// where given.
fn relay_reporting_to(
    folder: &Path,
    sets: Option<Arc<RunningCommandSets>>,
    thread_sessions: CodexThreadSessions,
) -> Arc<CodexExecRelay> {
    let command_output = Arc::new(PortRegistration::new("running commands"));
    if let Some(sets) = sets {
        assert!(command_output.register(sets).is_ok());
    }
    let spawner = Spawner::new(Handle::current()).expect("the spawner thread starts");
    let dependencies = Arc::new(CodexExecRelayDependencies {
        shells: Arc::new(crate::shells::CodexShellLookup::new(
            sidekicks_platforms::LoginEnvironment::fixed([]),
        )),
        lead_routes: Arc::new(|_, _| None),
        spawner: spawner.clone(),
        command_channel_root: folder.join("channels"),
        caller_processes: Arc::new(
            ProcessTableReader::for_this_program().expect("this program's reader builds"),
        ),
        input_waits: Arc::new(SystemInputWaitReader { spawner }),
        command_output,
        command_capture: Arc::new(PortRegistration::new("command capture")),
        edit_checkpoint: Arc::new(PortRegistration::new("edit checkpoint")),
        wrapper_program: std::env::current_exe().expect("the wrapper stand-in's path"),
        askpass_program: {
            let askpass = folder.join("askpass");
            std::fs::write(&askpass, []).expect("a path for the unused askpass");
            askpass
        },
        tasks: TaskTracker::new(),
    });
    CodexExecRelay::new(
        std::sync::Weak::new(),
        dependencies,
        thread_sessions,
        Arc::new(|| {}),
    )
}

// The dispatch side of an admitted conversation, without a real-time socket.
async fn conversation(
    relay: &CodexExecRelay,
    session_id: SessionId,
) -> (
    Arc<CodexExecutor>,
    RelayConnectionId,
    mpsc::Receiver<String>,
    FakeExecutor,
) {
    let (executor, fake) = initialized_executor().await;
    relay.take_executor(executor);
    let conversation = SessionEnvironment {
        session_id,
        kind: SessionEnvironmentKind::Conversation,
    };
    let (client, received) = mpsc::channel(16);
    let (executor, connection) = relay
        .attach_client(
            client,
            CancellationToken::new(),
            conversation.environment_id().into(),
            Some(conversation),
        )
        .expect("an executor runs");
    (executor, connection, received, fake)
}

// A relay for `session_id` in `folder` over an initialized fake executor, listening with the
// service's own environment admitted by a fresh token.
async fn listening_relay(session_id: SessionId, folder: &Path) -> ListeningRelay {
    let relay = relay_for(session_id, folder);
    let (executor, fake) = initialized_executor().await;
    relay.take_executor(executor);
    let endpoint = RelayEndpoint::listen(Arc::downgrade(&relay)).expect("the relay listens");
    *lock(&relay.endpoint) = Some(endpoint);
    let (url, presented) = admitted_environment(&relay, None);
    ListeningRelay {
        relay,
        fake,
        url,
        presented,
    }
}

// The address and the authorization header of the session environment `session_environment`, or
// of the service's own for `None`, admitted by `relay` now.
fn admitted_environment(
    relay: &CodexExecRelay,
    session_environment: Option<SessionEnvironment>,
) -> (String, String) {
    let added = relay
        .environment(session_environment)
        .expect("the relay admits the environment");
    let token = added
        .auth_bearer_token
        .expect("the environment carries its token");
    (added.exec_server_url, format!("Bearer {token}"))
}

// A connection to the relay at `url`, admitted by the authorization header `presented`.
async fn admitted_socket(url: &str, presented: &str) -> ClientSocket {
    let mut request = url.into_client_request().expect("a request");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(presented).expect("a header value"),
    );
    let (socket, _response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("the token is admitted");
    socket
}

// Sends `message` on `socket` as one text message.
async fn send_text(socket: &mut ClientSocket, message: &Value) {
    socket
        .send(Message::text(message.to_string()))
        .await
        .expect("the client writes");
}

// Sends `initialize` under id 1 on `socket` and reads its answer, the relay's executor's own
// under a session of the connection's own, whose id it answers.
async fn initialize(socket: &mut ClientSocket) -> String {
    send_text(
        socket,
        &json!({ "id": 1, "method": "initialize", "params": { "clientName": "codex" } }),
    )
    .await;
    let answer = next_text(socket).await;
    assert_eq!(answer["id"], 1, "{answer}");
    let session_id = answer["result"]["sessionId"]
        .as_str()
        .expect("the answer names the connection's session");
    assert_ne!(
        session_id, "executor-1",
        "the relay's own session is no connection's"
    );
    session_id.to_owned()
}

/// The next line the relay handed `client`, a queue attached to the executor, failing after a
/// bound.
async fn next_line(client: &mut mpsc::Receiver<String>) -> Value {
    let line = tokio::time::timeout(LINE_WAIT, client.recv())
        .await
        .expect("the relay answers its client in time")
        .expect("the client is still attached");
    serde_json::from_str(&line).expect("the relay writes JSON")
}

// The next line the executor reads, failing when none comes within the socket's wait.
async fn next_forwarded(fake: &mut FakeExecutor) -> Value {
    tokio::time::timeout(SOCKET_READ_WAIT, fake.next_sent())
        .await
        .expect("the relay forwards the message")
}

// Fails when the relay writes the executor anything within the quiet wait.
async fn assert_executor_quiet(fake: &mut FakeExecutor) {
    let read = tokio::time::timeout(QUIET_WAIT, fake.next_sent()).await;
    assert!(read.is_err(), "the executor read {read:?}");
}

// Fails when `socket` receives anything within the quiet wait.
async fn assert_quiet(socket: &mut ClientSocket) {
    let read = tokio::time::timeout(QUIET_WAIT, socket.next()).await;
    assert!(read.is_err(), "the connection received {read:?}");
}

fn command_id() -> CommandId {
    CommandId::new(CALL.to_owned()).expect("a call id is a command id")
}

async fn next_text<Stream>(socket: &mut Stream) -> Value
where
    Stream: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    match tokio::time::timeout(SOCKET_READ_WAIT, socket.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(text.as_str()).expect("JSON"),
        other => panic!("the client expected a text message, got {other:?}"),
    }
}

fn exited(process: &str) -> Value {
    json!({
        "method": "process/exited",
        "params": { "processId": process, "seq": 1, "exitCode": 3 },
    })
}
