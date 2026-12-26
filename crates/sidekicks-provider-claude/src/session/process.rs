//! One live Claude Code process: started on the daemon's spawner thread, written through one
//! ordered input queue, read by one output reader, and owned by one task that ends it as asked
//! and reads its exit once both its exit and its error output have ended. The exit closes the
//! control table and the input, then reaches the session's listener last, after every frame.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::future::poll_fn;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    ChildEnd, ChildExit, PinnedProcess, ProgramStart, Spawner, pin_child_process, secret_pipe,
};
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::driver::child_records::{
    ChildSecret, DaemonChildRecords, RecordedChild, spawn_recorded_child,
};
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;
use sidekicks_provider::port::agent_hook::HookDispatch;
use sidekicks_provider::port::raw_provider_messages::RawProviderMessages;
use sidekicks_provider::pricing::receiver::TelemetryTarget;
use sidekicks_provider::pricing::receiver::bearers::TelemetryHolderId;
use sidekicks_provider::process_exit::compose_process_exit;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::wsl::{self, GuestCommand, GuestFile};
use sidekicks_std::output_tail::{OutputTail, read_output_chunks};
use sidekicks_std::port_registration::PortRegistration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};

pub(crate) use self::account::ClaudeLaunchToken;
use self::account::ClaudeProcessAccount;
use self::child::own_child;
use self::stdin::{ClaudeInputWriter, LineGuard};
use crate::DESCRIPTOR;
use crate::account::ClaudeProbeFolders;
use crate::event_normalizer::is_claude_result_frame_kind;
use crate::mcp::config::ClaudeProjectToolServers;
use crate::run::routes::ClaudeRunRoutes;
use crate::session::control_requests::ClaudeControlRequests;
use crate::session::errors::{ClaudeSessionError, ClaudeUnansweredCause};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeControlSubtype, ClaudePermissionMode,
};
use crate::session::transport::inbound::{
    ClaudeControlAnswer, ClaudeInboundRequestEvent, ClaudeInboundRequestId,
};
use crate::session::transport::user_message::{ClaudeUserFrame, ClaudeWriteAttempt};
use crate::spawn::arguments::{CLAUDE_MCP_CONFIG_FLAG, CLAUDE_SETTINGS_FLAG};
use crate::spawn::command::compose_claude_command;
use crate::spawn::environment::CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::settings::ClaudeLaunchSettings;
use crate::spawn::settings::private_file::ClaudePrivateFile;
use crate::telemetry::{ClaudeExportRegistration, ClaudeExports};

pub(crate) mod account;
mod child;
mod stdin;
mod stdout;

pub(crate) use self::stdout::{
    CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeOutputReader, ClaudeStreamFrame,
};

/// How long `initialize` waits for its answer outside the start-up hooks Claude Code runs.
const CLAUDE_INITIALIZE_DEADLINE: Duration = Duration::from_secs(60);

/// How long `initialize` waits for its answer in all, start-up hooks included.
const CLAUDE_INITIALIZE_TOTAL_DEADLINE: Duration = Duration::from_mins(10);

/// How a Claude Code process ended: its exit, or the failure that kept its exit from being read.
pub(crate) type ClaudeProcessEnd = Result<ProcessExit, Arc<io::Error>>;

/// What one Claude Code process runs and for whom.
pub(crate) struct ClaudeProcessLaunch {
    /// The distribution where this process and its files live.
    pub(crate) guest: Option<std::sync::Arc<sidekicks_provider::wsl::GuestHome>>,
    /// The resolved program and the arguments put before the command line.
    pub(crate) start: ProgramStart,
    /// The command line after the program, before the project's tool servers and the settings
    /// document are named by their files.
    pub(crate) arguments: Vec<String>,
    /// The settings document, which the process reads from a file of its own.
    pub(crate) settings: ClaudeLaunchSettings,
    /// The working folder's own servers from the person's config, which the process reads from a
    /// file of its own, after the person's file; `None` where there are none to hand over.
    pub(crate) project_tool_servers: Option<ClaudeProjectToolServers>,
    /// The whole environment; nothing is inherited from the daemon.
    pub(crate) environment: Vec<(String, String)>,
    /// The folder the process starts in.
    pub(crate) working_folder: PathBuf,
    /// The provider session the process runs, named in its diagnostics.
    pub(crate) provider_session_id: String,
    /// The account whose home it runs on, named in its diagnostics as it is now, a session's
    /// shared with its stream; empty for a short read that names no account.
    pub(crate) account: ClaudeProcessAccount,
    /// A probe's selected folders and any token to hand to the process on its private pipe.
    pub(crate) token: Option<ClaudeLaunchToken>,
    /// Where the process exports its telemetry, under a token of its own minted at its start;
    /// `None` before the target is registered, and every exporter is off.
    pub(crate) telemetry_target: Option<Arc<TelemetryTarget>>,
}

/// Which arrivals a listener consumes. The reader always settles control replies directly.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeProcessOutput {
    /// No stream reader or provider callbacks.
    ControlReplies,
    /// A command-line turn reports its frames without a control dialog or startup hooks.
    Frames,
    /// A session or short command consumes frames and inbound requests in order.
    OrderedStream,
}

/// Takes what one process writes, on its reader and in the order read; every call returns at
/// once, never waiting on the session's task, so control answers keep settling.
pub(crate) trait ClaudeProcessListener: Send + Sync {
    /// Sessions always receive every frame and request, including permission checks.
    fn output(&self) -> ClaudeProcessOutput {
        ClaudeProcessOutput::OrderedStream
    }

    /// A mode observed on the reader, before any wait to deliver the frame.
    fn note_permission_mode(&self, _word: &str, _kind: &str) {}

    /// A session's permission watch at the instant the reader accepts an answer.
    fn permission_reports(&self) -> Option<watch::Receiver<Option<ClaudePermissionMode>>> {
        None
    }

    /// Accounts for the next frame or request and the IDs the reader still holds. A short
    /// reader with no room reports the overflow and stops the process instead of waiting.
    fn admit_arrival(
        &self,
        _bytes: usize,
        _requests: &mut dyn ExactSizeIterator<Item = &String>,
        _hooks: &HashSet<String>,
    ) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    /// Takes one stream frame.
    fn take_frame(&self, frame: ClaudeStreamFrame);

    /// Takes one request the process waits on, or its withdrawal of one.
    fn take_request(&self, event: ClaudeInboundRequestEvent);

    /// Takes the process's end, after every frame and request it wrote.
    fn take_exit(&self, end: ClaudeProcessEnd);

    /// Whether the lead `result` in `frame` ends the session's turn; an abort `result` for a
    /// `now` message ends nothing, since Claude Code runs that message as the next cycle.
    fn is_turn_ending(&self, frame: &ClaudeStreamFrame) -> bool;
}

/// The session turn the reader releases when it reads a lead `result` that ends it, and the
/// register the process's export is read for price through.
pub(crate) struct ClaudeTurnHolds {
    /// A single interrupted turn's validated settings, taken before spawning.
    pub(crate) resume_environment: Vec<(String, String)>,
    /// The queued answer included in this process's resume prompt.
    pub(crate) continuation: Option<ContinueDispatch>,
    /// The routes holding the turn.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// The session whose turn it is.
    pub(crate) session_id: SessionId,
    /// The driver's register of its session processes' exports.
    pub(crate) exports: Arc<ClaudeExports>,
}

/// Releases the session's turn on `routes` as the reader hands `listener` `frame`, where `frame`
/// is the lead `result` that ends the turn: a run's hold, and a command's only where `frame` is
/// that command's own `result`. A helper's `result` ends the helper's work, never the session's
/// turn, and a lead `result` the listener reads as ending nothing leaves the hold in place.
pub(crate) fn release_ended_turn(
    listener: &dyn ClaudeProcessListener,
    routes: &ClaudeRunRoutes,
    session_id: SessionId,
    frame: &ClaudeStreamFrame,
) {
    if is_claude_result_frame_kind(&frame.observation.frame_kind)
        && frame.observation.subagent_id.is_none()
        && listener.is_turn_ending(frame)
    {
        routes.settle_turn_holds(session_id, frame.observation.result_input_uuid);
    }
}

/// One live Claude Code process.
pub(crate) struct ClaudeCodeProcess {
    identity: ProviderProcessIdentity,
    pinned: Option<PinnedProcess>,
    guest_key: Option<uuid::Uuid>,
    input: ClaudeInputWriter,
    requests: ClaudeControlRequests,
    ends: Arc<ChildEnds>,
    end: watch::Receiver<Option<ClaudeProcessEnd>>,
    startup_hooks: watch::Receiver<usize>,
    // The `env` of the settings document the process started with, which a flag-settings patch
    // replaces whole.
    document_environment: BTreeMap<Cow<'static, str>, String>,
    // The process's place in the export register while it exports for a session.
    _export: Option<ClaudeExportRegistration>,
}

#[derive(Serialize)]
struct ControlRequestLine<'line> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    request_id: &'line str,
    request: &'line ClaudeControlRequest,
}

#[derive(Serialize)]
struct ControlResponseLine<'line> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    response: ControlSuccess<'line>,
}

#[derive(Serialize)]
struct ControlSuccess<'line> {
    subtype: &'static str,
    request_id: &'line str,
    response: &'line RawValue,
}

#[derive(Serialize)]
struct WithdrawalLine<'line> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    request_id: &'line str,
}

struct StartedChild {
    process_id: u32,
    pinned: Option<PinnedProcess>,
    guest_key: Option<uuid::Uuid>,
    input: Box<dyn AsyncWrite + Unpin + Send>,
    output: Box<dyn AsyncRead + Unpin + Send>,
    error: Box<dyn AsyncRead + Unpin + Send>,
    ends: Arc<ChildEnds>,
    wait: BoxFuture<'static, io::Result<ChildExit>>,
}

// What the owner settles once the process exited.
struct ProcessExitSettlement {
    reading: tokio::task::JoinHandle<()>,
    requests: ClaudeControlRequests,
    input: ClaudeInputWriter,
    end: watch::Sender<Option<ClaudeProcessEnd>>,
    listener: Arc<dyn ClaudeProcessListener>,
}

impl ClaudeCodeProcess {
    /// Starts the process on `spawner`'s thread, recorded in `child_records` until its reap and
    /// its spawn counted in `registry`, with its reader handing what it writes to `listener` and
    /// releasing `turn_holds`' turn at a turn-ending lead `result` and handing each line it reads
    /// to `raw_messages`. The launch's project tool servers and its settings, with the telemetry
    /// switches and the process's own telemetry token minted for its spawn sequence, are written
    /// to private files in `private_files_folder` first, named last on the command line in that
    /// order and removed, the token refused with them, at the reap or as the start fails; the
    /// launch's token is handed on a pipe the process alone inherits. Fails with `TelemetryBearer`
    /// as the telemetry token cannot be minted, with `ToolServersFile` or `SettingsFile` as a file
    /// cannot be written, and with `Spawn` carrying the record's error, the spawn's, the spawner's
    /// when its thread has ended, or `Unsupported` for a token on a system with no such pipe; a
    /// spawn whose working folder is gone fails `WorkingFolderGone`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the spawn's handles, its launch and private files folder, and what its reader \
                  hands on"
    )]
    pub(crate) async fn start(
        spawner: &Spawner,
        child_records: &Arc<dyn DaemonChildRecords>,
        registry: &ProviderProcessRegistry,
        mut launch: ClaudeProcessLaunch,
        private_files_folder: &Path,
        listener: Arc<dyn ClaudeProcessListener>,
        mut turn_holds: Option<ClaudeTurnHolds>,
        raw_messages: Arc<PortRegistration<Arc<dyn RawProviderMessages>>>,
    ) -> Result<Self, ClaudeLaunchError> {
        // Drawn before the settings file, so the token names the process the registry maps.
        let spawn_sequence = registry.mint_spawn_sequence();
        let telemetry_listener = match (&launch.guest, &launch.telemetry_target) {
            (Some(guest), Some(target)) => Some(
                wsl::ProviderLoopback::open(spawner, &guest.place, target.port())
                    .await
                    .map_err(ClaudeLaunchError::Spawn)?,
            ),
            _ => None,
        };
        let telemetry = launch
            .telemetry_target
            .map(|target| {
                let target = match &telemetry_listener {
                    Some(listener) => Arc::new(TelemetryTarget::new(
                        listener.port(),
                        Arc::clone(target.bearers()),
                    )),
                    None => target,
                };
                target
                    .bearers()
                    .mint(
                        DESCRIPTOR.provider_id(),
                        TelemetryHolderId::new(spawn_sequence),
                    )
                    .map(|bearer| (target, bearer))
            })
            .transpose()
            .map_err(ClaudeLaunchError::TelemetryBearer)?;
        let is_exporting = telemetry.is_some();
        let (settings_document, document_environment) = match launch.settings {
            ClaudeLaunchSettings::Daemon(mut settings) => {
                settings.set_telemetry_switches(
                    telemetry
                        .as_ref()
                        .map(|(target, bearer)| (target.as_ref(), bearer)),
                );
                (serde_json::to_vec(&settings), settings.env)
            }
            ClaudeLaunchSettings::ConfigSwitch(settings) => {
                (serde_json::to_vec(&settings), BTreeMap::new())
            }
        };
        let settings_document = settings_document.expect("the settings document always serializes");
        let mut arguments = launch.arguments;
        let ClaudeLaunchToken {
            value,
            selection,
            window,
        } = launch.token.unwrap_or_default();
        let continuation = turn_holds.as_mut().and_then(|holds| {
            launch.environment.append(&mut holds.resume_environment);
            holds.continuation.take()
        });
        let child = if let Some(guest) = &launch.guest {
            let mut files = Vec::with_capacity(2);
            if let Some(servers) = &launch.project_tool_servers {
                files.push(GuestFile {
                    flag: CLAUDE_MCP_CONFIG_FLAG.to_owned(),
                    document: String::from_utf8(servers.to_document())
                        .expect("serialized JSON is UTF-8"),
                });
            }
            files.push(GuestFile {
                flag: CLAUDE_SETTINGS_FLAG.to_owned(),
                document: String::from_utf8(settings_document).expect("serialized JSON is UTF-8"),
            });
            let command = GuestCommand::provider(
                &launch.start,
                arguments,
                launch.environment,
                launch.working_folder,
                files,
            );
            let mut check = selection
                .as_ref()
                .map(ClaudeProbeFolders::guest_check)
                .unwrap_or_default();
            let mut progress = |event| {
                if let Some(dispatch) = &continuation {
                    match event {
                        wsl::GuestDispatch::Sent => dispatch.queued(),
                        wsl::GuestDispatch::Refused => dispatch.refused(),
                    }
                }
            };
            check.progress = Some(&mut progress);
            let child = wsl::launch_checked(
                spawner,
                guest,
                command,
                value
                    .as_ref()
                    .map(|token| (CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE, token)),
                check,
                async {
                    if let Some(receipt) = &window {
                        receipt.begin_turn()?;
                    }
                    Ok(())
                },
                // The guest needs both complete frames. Recheck after any wait for
                // the socket up to and including the final secret frame.
                poll_fn(|_| {
                    if window.as_ref().is_some_and(|receipt| {
                        receipt.is_withdrawn() || Instant::now() >= receipt.deadline()
                    }) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .map_err(ClaudeLaunchError::Spawn)?;
            StartedChild {
                process_id: child.process_id,
                pinned: None,
                guest_key: Some(child.key),
                input: Box::new(child.input),
                output: Box::new(child.output),
                error: Box::new(child.error),
                ends: child.ends,
                wait: async move {
                    let _bearer = telemetry;
                    let _listener = telemetry_listener;
                    child.exit.await?
                }
                .boxed(),
            }
        } else {
            let mut private_files = Vec::with_capacity(2);
            if let Some(servers) = &launch.project_tool_servers {
                let servers_file =
                    ClaudePrivateFile::write(private_files_folder, servers.to_document(), None)
                        .await
                        .map_err(ClaudeLaunchError::ToolServersFile)?;
                arguments.push(CLAUDE_MCP_CONFIG_FLAG.to_owned());
                arguments.push(servers_file.path().to_string_lossy().into_owned());
                private_files.push(servers_file);
            }
            let settings_file = ClaudePrivateFile::write(
                private_files_folder,
                settings_document,
                telemetry.map(|(_target, bearer)| bearer),
            )
            .await
            .map_err(ClaudeLaunchError::SettingsFile)?;
            arguments.push(CLAUDE_SETTINGS_FLAG.to_owned());
            arguments.push(settings_file.path().to_string_lossy().into_owned());
            private_files.push(settings_file);
            let mut command = compose_claude_command(
                &launch.start,
                &arguments,
                &launch.environment,
                &launch.working_folder,
            );
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let secret = value
                .map(|token| {
                    let pipe = secret_pipe().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            "this system has no pipe to hand Claude Code its token on",
                        )
                    })?;
                    Ok::<_, io::Error>(ChildSecret {
                        pipe,
                        variable: CLAUDE_OAUTH_TOKEN_DESCRIPTOR_VARIABLE,
                        secret: token,
                    })
                })
                .transpose()
                .map_err(ClaudeLaunchError::Spawn)?;
            let (_guard, check) = selection.map(ClaudeProbeFolders::recorded_check).unzip();
            let spawned = spawn_recorded_child(
                spawner,
                child_records,
                command,
                secret,
                None,
                move |_, intent| {
                    if let Some(verify) = check {
                        verify(intent)?;
                    }
                    if let Some(dispatch) = continuation {
                        intent.carry_continue(dispatch)?;
                    }
                    if let Some(receipt) = window {
                        intent.carry_window(receipt)?;
                    }
                    Ok(())
                },
            )
            .await;
            let RecordedChild { mut child, record } = match spawned {
                Ok(spawned) => spawned,
                Err(error) => {
                    return Err(compose_spawn_failure(error, &launch.working_folder).await);
                }
            };
            let process_id = child.id().ok_or_else(|| {
                ClaudeLaunchError::Spawn(io::Error::other(
                    "the Claude Code process started with no id",
                ))
            })?;
            let pinned = match pin_child_process(process_id) {
                Ok(process) => Some(process),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "the Claude Code process could not be pinned for its command channel"
                    );
                    None
                }
            };
            let (ends_sender, ends) = ChildEnds::new();
            StartedChild {
                process_id,
                pinned,
                guest_key: None,
                input: Box::new(
                    child
                        .stdin()
                        .take()
                        .expect("the process's standard input is piped"),
                ),
                output: Box::new(
                    child
                        .stdout()
                        .take()
                        .expect("the process's standard output is piped"),
                ),
                error: Box::new(
                    child
                        .stderr()
                        .take()
                        .expect("the process's standard error is piped"),
                ),
                ends: Arc::new(ends_sender),
                wait: own_child(child, record, private_files, ends).boxed(),
            }
        };
        let identity = ProviderProcessIdentity {
            process_id: child.process_id,
            spawn_sequence,
        };
        // Registered once it runs, so an export of a process that never started is never held.
        let export = turn_holds.as_ref().filter(|_| is_exporting).map(|holds| {
            holds.exports.register(
                TelemetryHolderId::new(spawn_sequence),
                holds.session_id,
                launch.provider_session_id.clone(),
                Arc::clone(&holds.routes),
                launch.account.clone(),
            )
        });
        let input = ClaudeInputWriter::start(child.input);
        let withdrawing_input = input.clone();
        let requests = ClaudeControlRequests::new(Arc::new(move |request_id: &str| {
            withdrawing_input.enqueue_line(compose_withdrawal_line(request_id));
        }));
        let ends_sender = child.ends;
        let (startup_hooks_sender, startup_hooks) = watch::channel(0);
        let reader = ClaudeOutputReader::new(
            requests.clone(),
            Arc::clone(&listener),
            turn_holds,
            startup_hooks_sender,
            Arc::downgrade(&ends_sender),
            launch.provider_session_id,
            launch.account,
        );
        let reading = tokio::spawn(reader.read(child.output, raw_messages));
        let (end_sender, end) = watch::channel(None);
        let settlement = ProcessExitSettlement {
            reading,
            requests: requests.clone(),
            input: input.clone(),
            end: end_sender,
            listener,
        };
        tokio::spawn(async move {
            let (waited, tail) = tokio::join!(child.wait, read_error_tail(child.error));
            let exit = waited
                .map(|exit| (compose_process_exit(exit.clone(), tail), exit))
                .map_err(Arc::new);
            settlement.settle(exit).await;
        });
        Ok(Self {
            identity,
            pinned: child.pinned,
            guest_key: child.guest_key,
            input,
            requests,
            ends: ends_sender,
            end,
            startup_hooks,
            document_environment,
            _export: export,
        })
    }

    /// The `env` of the settings document the process started with: a flag-settings patch that
    /// sends `env` replaces it whole, so one carries it over with its own keys.
    pub(crate) fn document_environment(&self) -> &BTreeMap<Cow<'static, str>, String> {
        &self.document_environment
    }

    /// Sends `initialize` and settles on its answer, waiting at most 60 s outside the
    /// `SessionStart` and `Setup` hooks Claude Code runs as it starts and 10 minutes in all; at
    /// either deadline the request is withdrawn. Fails as `send_control_request` does.
    pub(crate) async fn send_initialize(
        &self,
        request: ClaudeControlRequest,
    ) -> Result<ClaudeControlAnswer, ClaudeSessionError> {
        let answer =
            self.send_control_request_within(request, CLAUDE_INITIALIZE_TOTAL_DEADLINE, None, None);
        tokio::select! {
            answered = answer => answered,
            () = wait_out_startup_deadline(self.startup_hooks.clone()) => {
                Err(ClaudeSessionError::Unanswered {
                    subtype: ClaudeControlSubtype::Initialize,
                    cause: ClaudeUnansweredCause::Deadline,
                })
            }
        }
    }

    /// Stops the process as a deliberate stop: closes its input, so an idle Claude Code tears
    /// itself down and finishes writing its conversation, and waits `exit_wait` for it to exit;
    /// then asks it to stop, which aborts a running turn. With no `kill_at` it settles once the
    /// process exited, killed once the grace passes; with one, every wait ends by `kill_at`, where
    /// the kill is asked and the end is not awaited.
    pub(crate) async fn stop(&self, exit_wait: Duration, kill_at: Option<Instant>) {
        if self.is_closed() {
            return;
        }
        self.input.close();
        let Some(kill_at) = kill_at else {
            if timeout(exit_wait, self.exited()).await.is_err() {
                self.ends.ask(ChildEnd::Stop);
                self.wait_for_exit().await;
            }
            return;
        };
        let input_close_end = (Instant::now() + exit_wait).min(kill_at);
        if timeout_at(input_close_end, self.wait_for_exit())
            .await
            .is_ok()
        {
            return;
        }
        // The owner reaps a killed process and retires its record without this wait.
        self.ends.stop_until(self.wait_for_exit(), kill_at).await;
    }

    /// How the process ended, once it has: its exit, read after its error output ended, or the
    /// failure that kept the exit from being read.
    pub(crate) async fn exited(&self) -> ClaudeProcessEnd {
        let mut end = self.end.clone();
        match end.wait_for(Option::is_some).await {
            Ok(ended) => ended
                .clone()
                .expect("the wait answers only once the end is set"),
            Err(_owner_ended) => Err(Arc::new(io::Error::other(
                "the Claude Code process's owner ended before reading its exit",
            ))),
        }
    }

    // Waits until the end is published, or its owner is gone; whoever reads the end awaits
    // `exited` itself.
    async fn wait_for_exit(&self) {
        let mut end = self.end.clone();
        let _is_owner_gone = end.wait_for(Option::is_some).await.is_err();
    }

    /// The operating system's id for the process and its place in the daemon's spawn count.
    pub(crate) fn identity(&self) -> ProviderProcessIdentity {
        self.identity
    }

    /// Whether the process has exited.
    pub(crate) fn is_closed(&self) -> bool {
        self.end.borrow().is_some()
    }

    /// Send a user message, retaining a hook's dispatch guard through the input queue.
    pub(crate) fn send_user_frame(
        &self,
        frame: ClaudeUserFrame,
        hook: Option<HookDispatch>,
    ) -> BoxFuture<'_, ClaudeWriteAttempt> {
        let bytes = compose_line(&frame);
        let guard = hook.map(LineGuard::Hook).or_else(|| {
            frame
                .continuation
                .map(|hand| LineGuard::Continue(hand, Instant::now() + CLAUDE_REQUEST_DEADLINE))
        });
        self.input
            .write_line(bytes, CLAUDE_REQUEST_DEADLINE, guard)
            .boxed()
    }

    /// Sends one control request and settles on its answer within `deadline`, failing as
    /// `send_control_request` does.
    async fn send_control_request_within(
        &self,
        request: ClaudeControlRequest,
        deadline: Duration,
        current: Option<ClaudeControlGuard>,
        answer_by: Option<Instant>,
    ) -> Result<ClaudeControlAnswer, ClaudeSessionError> {
        let pending = self.requests.open(request.subtype())?;
        let line = compose_line(&ControlRequestLine {
            frame_type: "control_request",
            request_id: &pending.request_id(),
            request: &request,
        });
        let guard = current.map(|check| LineGuard::Control(check, Default::default()));
        let remaining = || {
            answer_by.map_or(deadline, |end| {
                end.saturating_duration_since(Instant::now())
            })
        };
        let written = self.input.write_line(line, remaining(), guard).await;
        pending.answer_within(written, remaining()).await
    }
}

impl ClaudeProcessChannel for ClaudeCodeProcess {
    fn guest_key(&self) -> Option<uuid::Uuid> {
        self.guest_key
    }

    fn pinned_process(&self) -> Option<PinnedProcess> {
        self.pinned.clone()
    }

    fn send_control_request_if(
        &self,
        request: ClaudeControlRequest,
        current: Option<ClaudeControlGuard>,
        answer_by: Option<Instant>,
    ) -> BoxFuture<'_, Result<ClaudeControlAnswer, ClaudeSessionError>> {
        self.send_control_request_within(request, CLAUDE_REQUEST_DEADLINE, current, answer_by)
            .boxed()
    }

    fn answer_inbound_request(
        &self,
        request_id: ClaudeInboundRequestId,
        answer: Box<RawValue>,
    ) -> BoxFuture<'_, ClaudeWriteAttempt> {
        let line = compose_line(&ControlResponseLine {
            frame_type: "control_response",
            response: ControlSuccess {
                subtype: "success",
                request_id: &request_id.wire,
                response: &answer,
            },
        });
        self.input
            .write_line(
                line,
                CLAUDE_REQUEST_DEADLINE,
                Some(LineGuard::Inbound(request_id.withdrawn)),
            )
            .boxed()
    }

    fn write_user_frame(&self, frame: ClaudeUserFrame) -> BoxFuture<'_, ClaudeWriteAttempt> {
        self.send_user_frame(frame, None)
    }

    fn terminate(&self) -> BoxFuture<'_, ()> {
        async move {
            self.ends.ask(ChildEnd::Stop);
            self.wait_for_exit().await;
        }
        .boxed()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.stop(CLAUDE_REQUEST_DEADLINE, None).boxed()
    }
}

// The failure of a spawn that failed with `error`: `WorkingFolderGone` where `working_folder` is
// gone, since no start can succeed there and the system's error names no folder, and `Spawn`
// otherwise.
async fn compose_spawn_failure(error: io::Error, working_folder: &Path) -> ClaudeLaunchError {
    if matches!(tokio::fs::try_exists(working_folder).await, Ok(false)) {
        ClaudeLaunchError::WorkingFolderGone {
            folder: working_folder.to_owned(),
            source: error,
        }
    } else {
        ClaudeLaunchError::Spawn(error)
    }
}

fn compose_withdrawal_line(request_id: &str) -> Vec<u8> {
    compose_line(&WithdrawalLine {
        frame_type: "control_cancel_request",
        request_id,
    })
}

// One input line: the frame's JSON and its newline.
fn compose_line(frame: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(frame)
        .expect("an input frame holds only strings, numbers and JSON, which always serialize");
    line.push(b'\n');
    line
}

// Ends once `initialize` has waited its deadline outside the start-up hooks: the clock runs only
// while no `SessionStart` or `Setup` hook is running. Once the reader has ended, the hooks it
// counted last stand.
async fn wait_out_startup_deadline(mut running_hooks: watch::Receiver<usize>) {
    let mut left = CLAUDE_INITIALIZE_DEADLINE;
    loop {
        if running_hooks
            .wait_for(|running| *running == 0)
            .await
            .is_err()
        {
            if *running_hooks.borrow() == 0 {
                tokio::time::sleep(left).await;
            } else {
                std::future::pending::<()>().await;
            }
            return;
        }
        let started = Instant::now();
        // The borrow the wait answers with is let go before any later wait.
        let has_hook_started = tokio::select! {
            () = tokio::time::sleep(left) => return,
            hook_started = running_hooks.wait_for(|running| *running > 0) => hook_started.is_ok(),
        };
        left = left.saturating_sub(started.elapsed());
        if !has_hook_started {
            tokio::time::sleep(left).await;
            return;
        }
    }
}

impl ProcessExitSettlement {
    async fn settle(self, read: Result<(ProcessExit, ChildExit), Arc<io::Error>>) {
        if let Err(error) = self.reading.await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the Claude Code process's output reader ended without finishing"
            );
        }
        let detail = match &read {
            Ok((_, child_exit)) => describe_exit(child_exit),
            Err(_) => "Its exit could not be read.".to_owned(),
        };
        self.requests.close_on_exit(detail);
        self.input.close();
        let end = read.map(|(exit, _)| exit);
        self.end.send_replace(Some(end.clone()));
        self.listener.take_exit(end);
    }
}

// The exit in the words a request the process can no longer answer fails with.
fn describe_exit(child_exit: &ChildExit) -> String {
    match &child_exit.signal_name {
        Some(signal) => format!("It was ended by {signal}."),
        None => format!("It exited with code {}.", child_exit.exit_code),
    }
}

// Reads the error output to its end into one tail, chunk by chunk as each arrives. A read that
// fails ends the tail where it stands, so the exit is still read.
async fn read_error_tail(
    standard_error: impl AsyncRead + Unpin,
) -> OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN> {
    let mut tail = OutputTail::new();
    read_output_chunks(
        standard_error,
        "the Claude Code process's error output",
        |chunk| tail.push(chunk),
    )
    .await;
    tail
}

#[cfg(test)]
mod tests;
