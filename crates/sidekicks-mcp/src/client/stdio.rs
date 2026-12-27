//! A tool server the daemon starts as a child and talks to over its standard input and output.
//!
//! - It starts on the daemon's spawner thread, leading a process group of its own so a stop
//!   reaches what it started too, prepared as every child of the daemon is, in the environment a
//!   conversation's commands get, or a provider process's own, with the server's own values laid
//!   over it, its program joined
//!   onto its folder when it is a relative path and found along that environment's `PATH` when it
//!   is a bare name.
//! - Its error output goes to the service log line by line and into the bounded tail its exit
//!   carries, so a server that dies during startup or later says why.
//! - It closes as the protocol asks: its input closed, 2 s, `SIGTERM` to its group, 2 s, then a
//!   kill of the group; a connection dropped unclosed kills it at once.

use std::error::Error;
use std::io::{self, BufRead as _, Write as _};
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use process_wrap::tokio::ChildWrapper;
use rmcp::transport::async_rw::AsyncRwTransport;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_platforms::{
    ChildEnd, PathRules, Spawner, ask_child_to_stop, find_executables, read_child_exit,
    wrap_group_child_command,
};
use sidekicks_provider::child_ending::ChildEnds;
pub use sidekicks_provider::driver::command_sandbox::stdio::STDIO_SERVER_MODE;
use sidekicks_provider::driver::command_sandbox::stdio::apply_server_environment;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::names_windows_program;
use sidekicks_provider::driver::mcp_server::resources::{McpProgramSandbox, McpServerOpening};
use sidekicks_provider::process_exit::compose_process_exit;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, SpawnEnvironmentError, build_conversation_command_environment,
    remove_environment_names,
};
use sidekicks_provider::wsl::{self, GuestCommand};
use sidekicks_std::output_tail::{NO_OUTPUT, OutputTail, read_output_chunks};
use sidekicks_std::standard_error::write_error_line;
use sidekicks_std::utf8_stream::Utf8StreamDecoder;
use sidekicks_workflow::secrets::redaction::RunRedaction;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::watch;

use crate::client::connection::{
    McpConnectionError, McpConnectionScope, McpConnectionStart, McpServerConnection,
};
use crate::client::raw_copy::{RawLineTee, RawReplyCopy};

/// How long a closed server may take to end after its input closed, and again after `SIGTERM`.
const CLOSE_STEP_WAIT: Duration = Duration::from_secs(2);

/// How long the error output is read on after the process ended, for what it wrote last.
const ERROR_OUTPUT_DRAIN: Duration = Duration::from_millis(250);

/// The longest error-output line the service log takes; the rest of the line is left out.
const LOGGED_LINE_MAX_BYTES: usize = 4 * 1024;

/// The tail of a server's error output a failed start or an exit carries: the last 32,768 code
/// points a terminal shows of it.
type ErrorOutputTail = OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>;

/// How a stdio server's process ended: its exit with its error output's tail, or why its end
/// could not be read.
pub(super) type ProcessEnd = Result<ProcessExit, Arc<ProcessWaitError>>;

/// The output can arrive before a guest disconnects without returning an exit status.
#[derive(Debug, thiserror::Error)]
#[error("could not read how the tool server ended")]
pub(super) struct ProcessWaitError {
    #[source]
    cause: io::Error,
    /// The same terminal text the exit would have carried.
    pub(super) output: String,
}

/// The last lines of a process that exited during startup or after connecting.
pub(super) fn process_output(exit: &ProcessExit) -> &str {
    match exit {
        ProcessExit::Code(end) => end.output_tail.as_str(),
        ProcessExit::Signal(end) => end.output_tail.as_str(),
        ProcessExit::Silent(end) => end.output_tail.as_str(),
    }
}

/// A tool server the daemon starts as a child and talks to over its standard input and output.
#[derive(Serialize, Deserialize)]
pub(crate) struct McpStdioServer {
    /// The program: an absolute path, or a name or relative path found as a shell finds it.
    pub(crate) program: PathBuf,
    /// Its arguments.
    pub(crate) arguments: Vec<String>,
    /// The environment values its entry holds, laid over its base environment.
    pub(crate) environment: Vec<(String, String)>,
    /// The folder it starts in, where the entry names one.
    pub(crate) working_folder: Option<PathBuf>,
    /// How long its start may take, `None` for the 30 s default.
    #[serde(skip)]
    pub(crate) startup_timeout: Option<Duration>,
}

/// The original driver and policy for a protected local server.
#[derive(Clone)]
pub(super) struct McpServerSandbox {
    /// The binding's driver, used for native starts.
    pub(super) driver: Arc<dyn ProviderDriver>,
    /// The provider whose sandbox applies in the guest.
    pub(super) provider: ProviderId,
    /// Protection in the provider's own place.
    pub(super) policy: McpProgramSandbox,
}

struct ServerPipes {
    input: Box<dyn AsyncWrite + Unpin + Send>,
    output: Box<dyn AsyncRead + Unpin + Send>,
    process: StdioProcess,
}

impl McpServerSandbox {
    async fn start(
        self,
        spawner: &Spawner,
        scope: &McpConnectionScope,
        redaction: RunRedaction,
        profiles: Vec<serde_json::Value>,
    ) -> io::Result<ServerPipes> {
        let mut sandbox = self.policy.command;
        sandbox.profiles = profiles;
        let child = sandbox
            .connect(
                self.provider,
                scope.distribution.as_ref().map(|(place, _)| place),
                self.driver.as_ref(),
                spawner,
                &self.policy.records,
            )
            .await?;
        Ok(ServerPipes {
            input: child.input,
            output: child.output,
            process: StdioProcess::observed(
                child.ends,
                Some(child.error),
                &scope.server_name,
                redaction,
                child.exit,
            ),
        })
    }
}

// Do not send the server's private values until the helper has started. Wait for the second
// marker so the helper's buffered input cannot consume any of the protocol's first request.
const HELPER_READY: u8 = 0;

impl ServerPipes {
    async fn native(
        spawner: &Spawner,
        server: McpStdioServer,
        server_name: McpServerName,
        redaction: RunRedaction,
        opening: Option<McpServerOpening>,
    ) -> io::Result<Self> {
        let daemon_pid = std::process::id();
        let verify = opening
            .clone()
            .map(|opening| async move { opening.verify().await.map_err(io::Error::other) }.boxed());
        spawner
            .run_checked(verify, move || {
                let program = find_server_program(&server)?;
                let mut command = Command::new(program);
                command
                    .args(&server.arguments)
                    .env_clear()
                    .envs(server.environment)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if let Some(working_folder) = &server.working_folder {
                    command.current_dir(working_folder);
                }
                if let Some(opening) = opening {
                    opening.check().map_err(io::Error::other)?;
                }
                let mut child = wrap_group_child_command(command, daemon_pid).spawn()?;
                let output = child.inner_mut().stdout().take();
                let input = child.inner_mut().stdin().take();
                let error = child.inner_mut().stderr().take();
                // A canceled caller drops the spawner's reply. Install the group reaper first.
                let process = StdioProcess::supervise(child, error, &server_name, redaction);
                let (Some(output), Some(input)) = (output, input) else {
                    return Err(io::Error::other(
                        "the tool server's standard streams were not piped",
                    ));
                };
                Ok(Self {
                    input: Box::new(input),
                    output: Box::new(output),
                    process,
                })
            })
            .await?
    }

    async fn send_server(&mut self, server: McpStdioServer) -> io::Result<()> {
        self.read_ready().await?;
        let mut frame = serde_json::to_vec(&server)?;
        frame.push(b'\n');
        self.input.write_all(&frame).await?;
        self.input.flush().await?;
        self.read_ready().await
    }

    async fn read_ready(&mut self) -> io::Result<()> {
        if self.output.read_u8().await? != HELPER_READY {
            return Err(io::Error::other(
                "The sandbox did not start the tool server helper.",
            ));
        }
        Ok(())
    }
}

/// Runs inside the provider sandbox, replacing the helper with the configured server.
/// Fails without launching it if the private startup frame was interrupted.
pub fn run_stdio_server() -> ExitCode {
    let error = match read_server_command() {
        Ok(mut command) => sidekicks_platforms::exec_command(&mut command),
        Err(error) => error,
    };
    write_error_line(&format!("Could not start the tool server. {error}"));
    ExitCode::FAILURE
}

fn read_server_command() -> io::Result<std::process::Command> {
    let ready = || {
        let mut output = io::stdout().lock();
        output.write_all(&[HELPER_READY])?;
        output.flush()
    };
    ready()?;
    let mut frame = Vec::new();
    io::stdin().lock().read_until(b'\n', &mut frame)?;
    if frame.pop() != Some(b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let server: McpStdioServer = serde_json::from_slice(&frame)?;
    let program = find_server_program(&server)?;
    let mut command = std::process::Command::new(program);
    command.args(server.arguments);
    apply_server_environment(&mut command, server.environment);
    if let Some(folder) = server.working_folder {
        command.current_dir(folder);
    }
    ready()?;
    Ok(command)
}

/// The environment a stdio server's own values are laid over.
#[derive(Clone, Copy)]
pub(crate) enum McpServerBaseEnvironment<'a> {
    /// A conversation command's, built for the session.
    #[expect(
        dead_code,
        reason = "the session's tool-server connection opener starts its servers in it"
    )]
    Conversation(&'a ProviderEnvironmentRequest<'a>),
    /// A provider process's whole environment, which that provider starts its own servers in.
    ProviderProcess(&'a [(String, String)]),
}

/// A running stdio server's process, waited on by a task of its own that takes each end asked of
/// it and publishes how it ended. Dropped, the process is killed.
pub(crate) struct StdioProcess {
    ends: Arc<ChildEnds>,
    end: watch::Receiver<Option<ProcessEnd>>,
}

impl McpServerConnection {
    /// Starts `server` on `spawner`'s thread in `base` with the server's own values over it, and
    /// opens a connection over its standard streams, its output teed into the raw copy. Fails when
    /// the environment cannot be built, the process cannot start (`NotFound` for a program no
    /// search finds), or the server does not complete its start in time or its first tools read;
    /// past the spawn, the error carries the process's exit if it arrived before the deadline.
    pub(crate) async fn start_stdio(
        spawner: &Spawner,
        server: McpStdioServer,
        base: McpServerBaseEnvironment<'_>,
        mut scope: McpConnectionScope,
        sandbox_profiles: Vec<serde_json::Value>,
    ) -> Result<Self, McpConnectionError> {
        let mut start = McpConnectionStart::stdio(server.startup_timeout, None);
        let rules = if scope.distribution.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        let environment = compose_server_environment(base, &server.environment, rules)?;
        // A server can echo its entry's values in a failure, split over several writes.
        let redaction = RunRedaction::new(
            &server
                .environment
                .iter()
                .map(|(_, value)| value)
                .chain(server.arguments.iter())
                .map(|value| SecretString::from(value.as_str()))
                .collect::<Vec<_>>(),
        );
        if scope.distribution.is_some()
            && names_windows_program(&server.program.to_string_lossy(), &server.arguments)
        {
            return Err(McpConnectionError::Start(io::Error::new(
                io::ErrorKind::Unsupported,
                "The tool server names a Windows program.",
            )));
        }
        let server = McpStdioServer {
            environment,
            ..server
        };
        let opening = scope.opening.take();
        if let Some(opening) = &opening {
            opening
                .check()
                .map_err(io::Error::other)
                .map_err(McpConnectionError::Start)?;
        }
        let pipes = if let Some(sandbox) = scope.sandbox.take() {
            let mut pipes = start
                .launch(sandbox.start(spawner, &scope, redaction, sandbox_profiles))
                .await?;
            if let Err(error) = start.launch(pipes.send_server(server)).await {
                drop((pipes.input, pipes.output));
                start.hold(pipes.process);
                return Err(start.end_failed_start(error).await);
            }
            pipes
        } else if let Some((place, _)) = scope.distribution.as_ref() {
            let working_folder = server.working_folder.ok_or_else(|| {
                McpConnectionError::Start(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "No working folder for the tool server.",
                ))
            })?;
            let command = GuestCommand {
                program: server.program,
                arguments: server.arguments,
                environment: server.environment,
                working_folder,
                files: Vec::new(),
            };
            let child = start
                .launch(wsl::launch_tool(spawner, place, command, opening.as_ref()))
                .await?;
            let process = StdioProcess::observed(
                child.ends,
                Some(child.error),
                &scope.server_name,
                redaction,
                async move { child.exit.await.map_err(io::Error::other)? },
            );
            ServerPipes {
                input: Box::new(child.input),
                output: Box::new(child.output),
                process,
            }
        } else {
            start
                .launch(ServerPipes::native(
                    spawner,
                    server,
                    scope.server_name.clone(),
                    redaction,
                    opening,
                ))
                .await?
        };
        start.hold(pipes.process);
        let raw = RawReplyCopy::default();
        let transport =
            AsyncRwTransport::new_client(RawLineTee::new(pipes.output, raw.clone()), pipes.input);
        Self::open(transport, raw, scope, start).boxed().await
    }

    /// A descendant can still hold the pipes after the server itself exited.
    pub(super) fn process_ended(&self) -> bool {
        self.process.as_ref().is_some_and(|process| {
            process.end.has_changed().is_err() || process.end.borrow().is_some()
        })
    }

    /// Follow only the supervisor's result. The wait keeps neither the transport nor the
    /// process alive. A server at an address has no process to watch.
    pub(super) fn wait_for_process_end(&self) -> Option<impl Future<Output = ProcessEnd> + use<>> {
        self.process.as_ref().map(StdioProcess::end)
    }
}

impl StdioProcess {
    /// Waits on `child` in a task of its own, reading `error_output` into the service log under
    /// `server_name` and into the tail its end carries.
    pub(super) fn supervise(
        child: Box<dyn ChildWrapper>,
        error_output: Option<tokio::process::ChildStderr>,
        server_name: &McpServerName,
        redaction: RunRedaction,
    ) -> Self {
        let (ends, asked) = ChildEnds::new();
        Self::observed(
            Arc::new(ends),
            error_output,
            server_name,
            redaction,
            supervise_child(child, asked),
        )
    }

    fn observed(
        ends: Arc<ChildEnds>,
        error_output: Option<impl AsyncRead + Unpin + Send + 'static>,
        server_name: &McpServerName,
        redaction: RunRedaction,
        exit: impl Future<Output = io::Result<sidekicks_platforms::ChildExit>> + Send + 'static,
    ) -> Self {
        let server = server_name.as_str().to_owned();
        let (published, end) = watch::channel(None);
        tokio::spawn(async move {
            let mut tail = ErrorOutputTail::new();
            let status = match error_output {
                Some(error_output) => {
                    read_error_output(error_output, &server, &mut tail, &redaction, exit).await
                }
                None => exit.await,
            };
            // Stripping a color or cursor sequence can bring parts of a private value
            // together again. Check the displayed text before the final tail cut.
            if let std::borrow::Cow::Owned(clean) = redaction.scrub(tail.shown_text()) {
                tail = ErrorOutputTail::new();
                tail.push(clean.as_bytes());
            }
            published.send_replace(Some(match status {
                Ok(exit) => Ok(compose_process_exit(exit, tail)),
                Err(cause) => Err(Arc::new(ProcessWaitError {
                    cause,
                    output: sidekicks_ipc::redaction::sanitize_failure_reason(
                        &tail.into_text(),
                        PROVIDER_FAILURE_DETAIL_MAX_LEN,
                    ),
                })),
            }));
        });
        Self { ends, end }
    }

    /// How the process ended, once it did.
    fn end(&self) -> impl Future<Output = ProcessEnd> + use<> {
        let mut end = self.end.clone();
        async move {
            match end.wait_for(Option::is_some).await {
                Ok(ended) => ended
                    .clone()
                    .expect("the wait returns only once the end is published"),
                Err(_supervisor_gone) => Err(Arc::new(ProcessWaitError {
                    cause: io::Error::other("the tool server's process was no longer waited on"),
                    output: NO_OUTPUT.to_owned(),
                })),
            }
        }
    }

    /// Ask for a group kill immediately, even if no time remains to wait for the exit.
    pub(super) fn kill(&self) -> impl Future<Output = ProcessEnd> + '_ {
        self.ends.ask(ChildEnd::Kill);
        self.end()
    }

    /// Ends a process whose input was just closed: 2 s for it to end, then `SIGTERM` to its group
    /// and 2 s more, then a kill of the group. Never fails.
    pub(super) async fn close(&self) {
        for end in [ChildEnd::Stop, ChildEnd::Kill] {
            if tokio::time::timeout(CLOSE_STEP_WAIT, self.end())
                .await
                .is_ok()
            {
                return;
            }
            self.ends.ask(end);
        }
        if let Err(error) = self.end().await {
            tracing::warn!(
                error = &*error as &(dyn Error + 'static),
                "a closed tool server's end could not be read"
            );
        }
    }
}

// The server's program as an absolute path, so the start sets `PATH` and still runs through the
// system's spawn rather than a fork: as configured when it is one; else, when it holds a separator,
// joined onto the server's folder; else the first executable file along `environment`'s `PATH`, a
// relative entry joined onto the server's folder as `execvp` resolves it. The server's folder is
// joined onto the daemon's own when it is relative or missing. Reads the file system, so it runs on
// the spawner's thread. Fails with `NotFound` when no search finds it, `InvalidInput` for a program
// that is not text, and with the read of the daemon's folder.
fn find_server_program(server: &McpStdioServer) -> io::Result<PathBuf> {
    if server.program.is_absolute() {
        return Ok(server.program.clone());
    }
    let name = server.program.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the tool server's program is not text",
        )
    })?;
    let folder = match &server.working_folder {
        Some(working_folder) if working_folder.is_absolute() => working_folder.clone(),
        Some(working_folder) => std::env::current_dir()?.join(working_folder),
        None => std::env::current_dir()?,
    };
    find_executables(name, &server.environment, &folder, &[])
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("the tool server's program {name} names no executable file"),
            )
        })
}

/// The server's environment: `base`, with every value starting with `()` left out, as a shell
/// exports a function, then the server's own values over it.
fn compose_server_environment(
    base: McpServerBaseEnvironment<'_>,
    server_environment: &[(String, String)],
    rules: PathRules,
) -> Result<Vec<(String, String)>, SpawnEnvironmentError> {
    let (mut environment, rules) = match base {
        McpServerBaseEnvironment::Conversation(request) => (
            build_conversation_command_environment(request)?,
            request.session.rules,
        ),
        McpServerBaseEnvironment::ProviderProcess(environment) => (environment.to_vec(), rules),
    };
    environment.retain(|(_, value)| !value.starts_with("()"));
    let server_names: Vec<&str> = server_environment
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    remove_environment_names(&mut environment, &server_names, rules);
    environment.extend(server_environment.iter().cloned());
    Ok(environment)
}

/// Waits on `child` until it ends, sending each end `asked` brings and killing it when `asked`
/// closes.
async fn supervise_child(
    mut child: Box<dyn ChildWrapper>,
    mut asked: watch::Receiver<Option<ChildEnd>>,
) -> io::Result<sidekicks_platforms::ChildExit> {
    let mut asked_end = None;
    let mut is_dropped = false;
    let status = loop {
        let next = tokio::select! {
            status = child.wait() => Ok(status),
            change = asked.changed(), if !is_dropped => Err(change.ok().and_then(|()| *asked.borrow_and_update())),
        };
        let end = match next {
            Ok(status) => break status,
            Err(Some(end)) => end,
            Err(None) => {
                is_dropped = true;
                ChildEnd::Kill
            }
        };
        let sent = match end {
            // The child leads its own session, so the stop reaches its whole group.
            ChildEnd::Stop => ask_child_to_stop(&mut *child),
            ChildEnd::Kill => child.start_kill(),
        };
        match sent {
            Ok(()) => asked_end = Some(end),
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a tool server's process could not be asked to end"
            ),
        }
    };
    Ok(read_child_exit(&status?, asked_end))
}

/// Waits for the process while reading its error output into the tail and logging each line
/// up to 4 KiB. Drains briefly after exit in case another process still holds the pipe.
async fn read_error_output(
    error_output: impl AsyncRead + Unpin,
    server: &str,
    tail: &mut ErrorOutputTail,
    redaction: &RunRedaction,
    exit: impl Future<Output = io::Result<sidekicks_platforms::ChildExit>>,
) -> io::Result<sidekicks_platforms::ChildExit> {
    let mut line = Vec::new();
    let what = format!("the error output of tool server '{server}'");
    let mut record = |chunk: &[u8]| {
        tail.push(chunk);
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            let (body, is_line_end) = match piece.split_last() {
                Some((b'\n', body)) => (body, true),
                _ => (piece, false),
            };
            let room = LOGGED_LINE_MAX_BYTES.saturating_sub(line.len());
            line.extend_from_slice(&body[..body.len().min(room)]);
            if is_line_end {
                log_error_output_line(server, &line);
                line.clear();
            }
        }
    };
    let mut scrubber = redaction.stream();
    let status = {
        let reading =
            read_output_chunks(error_output, &what, |chunk| record(&scrubber.push(chunk)));
        tokio::pin!(reading, exit);
        tokio::select! {
            biased;
            status = &mut exit => {
                let _drain = tokio::time::timeout(ERROR_OUTPUT_DRAIN, reading).await;
                status
            }
            () = &mut reading => exit.await,
        }
    };
    // Even a timed-out drain owes the last bytes held back for a split secret.
    record(&scrubber.finish());
    if !line.is_empty() {
        log_error_output_line(server, &line);
    }
    status
}

fn log_error_output_line(server: &str, line: &[u8]) {
    let line = sidekicks_ipc::redaction::sanitize_failure_reason(
        &error_output_line_text(line),
        LOGGED_LINE_MAX_BYTES,
    );
    tracing::info!(server, line = %line, "a tool server wrote to its error output");
}

// A logged line as text: its `\r` dropped, a character the 4 KiB cut split at its end left out,
// and each other invalid sequence read as U+FFFD.
fn error_output_line_text(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut text = String::with_capacity(line.len());
    Utf8StreamDecoder::default().push(line, |piece| text.push_str(piece));
    text
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use serde_json::json;
    use sidekicks_platforms::{POSIX_SHELL, Spawner, shell_line_command, wrap_group_child_command};
    use tokio::io::AsyncReadExt as _;

    use super::StdioProcess;
    use crate::client::connection::McpConnectionStart;
    use crate::client::test_server::{
        Reply, method_not_found, start_test_server, test_client, test_scope, v1_initialize_result,
    };

    // Mutations: in `StdioProcess::close`, skip the `Stop` step; or in `start_stdio` and here,
    // spawn through `wrap_child_command`, whose stop reaches the shell alone, which then waits on
    // its child until the kill.
    #[tokio::test]
    async fn a_server_that_ignores_its_closed_input_ends_after_sigterm_to_its_group() {
        let (client, _card) = test_client();
        let scope = test_scope(&client);
        let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
        // The server waits on a child of its own once asked to stop, and the child says it was
        // asked too before it ends.
        let script = "trap 'wait $child; exit 0' TERM; \
                      (trap 'echo asked; exit 0' TERM; while :; do sleep 0.05; done) & \
                      child=$!; wait $child";
        let mut command = shell_line_command(Path::new(POSIX_SHELL), script);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let daemon_pid = std::process::id();
        let mut child = spawner
            .run(move || wrap_group_child_command(command, daemon_pid).spawn())
            .await
            .and_then(|spawned| spawned)
            .expect("the child starts");
        let mut output = child
            .inner_mut()
            .stdout()
            .take()
            .expect("the output is piped");
        let process = StdioProcess::supervise(
            child,
            None,
            &scope.server_name,
            super::RunRedaction::new(&[]),
        );
        let (opened, _server) = start_test_server(
            scope,
            Box::new(|method, _params| match method {
                "initialize" => Reply::Answer(json!({ "result": v1_initialize_result() })),
                "tools/list" => Reply::Answer(json!({ "result": { "tools": [] } })),
                _ => method_not_found(),
            }),
            McpConnectionStart::stdio(None, Some(process)),
        )
        .await;
        let connection = opened.expect("the connection opens");
        let closing = Instant::now();

        connection.close().await;

        let took = closing.elapsed();
        assert!(
            took >= Duration::from_secs(2) && took < Duration::from_secs(4),
            "the close waits 2 s, then the group ends on SIGTERM, not at the kill: {took:?}"
        );
        let mut said = String::new();
        tokio::time::timeout(Duration::from_secs(1), output.read_to_string(&mut said))
            .await
            .expect("every holder of the output ended")
            .expect("the output reads");
        assert_eq!(said, "asked\n");
    }
}
