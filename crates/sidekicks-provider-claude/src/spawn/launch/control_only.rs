//! The Claude Code processes that keep nothing: brought up only to answer control requests, with
//! no hooks and no conversation kept, for the sign-in probe, the model catalog and the build's
//! version, settings, an account's MCP servers and the MCP server probe, each in the daemon's empty
//! folder unless a read needs another. Each is closed once its reads are done, as a session closes.
//! A stopped conversation's rename starts the same short process, resuming that conversation.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_ACCOUNT_EMAIL_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::lenient_json::{read_is_non_empty_text, read_lenient};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};

use crate::handshake_register::commands::ClaudeCommands;
use crate::session::context_reading::request_claude_context_usage;
use crate::session::distribution::Request;
use crate::session::errors::ClaudeSessionError;
use crate::session::inspector_reads::ClaudeMemoryAnswer;
use crate::session::permission_level::supports_claude_sandbox;
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeCodeProcess, ClaudeLaunchToken, ClaudeProcessEnd,
    ClaudeProcessLaunch, ClaudeProcessLifetime, ClaudeProcessListener, ClaudeProcessOutput,
    ClaudeStreamFrame,
};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeControlSubtype, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::inbound::{ClaudeControlAnswer, ClaudeInboundRequestEvent};
use crate::session::transport::readings::{ClaudeCatalogRead, ClaudeModelCatalogReading};
use crate::spawn::arguments::{CLAUDE_NO_MCP_SERVERS, NO_BUILT_IN_TOOLS, NO_MCP_TOOLS};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::spawn::settings::{ClaudeLaunchSettings, ClaudeSpawnSettings};

/// The command line every short process starts with: stream-json both ways, each frame written.
pub(super) const CLAUDE_SHORT_PROCESS_ARGUMENTS: [&str; 6] = [
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
];

/// The command line of a process that keeps nothing.
pub(crate) const CLAUDE_CONTROL_ONLY_ARGUMENTS: [&str; 7] = {
    let [print, input, input_format, output, output_format, verbose] =
        CLAUDE_SHORT_PROCESS_ARGUMENTS;
    [
        print,
        input,
        input_format,
        output,
        output_format,
        verbose,
        "--no-session-persistence",
    ]
};

// The source an `initialize` reply names for a sign-in it does not have.
const CLAUDE_NO_SIGN_IN_SOURCE: &str = "none";

/// Claude Code's own word for a claude.ai subscription's sign-in, as its `auth status` names it.
pub(crate) const CLAUDE_SUBSCRIPTION_SOURCE: &str = "claude.ai";

// Short reads can wait on control replies before draining their stream. Bound small arrivals
// and outstanding IDs separately by count, and their combined bytes by one maximum line.
const SHORT_PROCESS_PENDING_LIMIT: usize = 256;

/// Each queued arrival holds its share of the byte budget until it is read.
pub(crate) type ClaudeShortProcessMessage =
    (ClaudeShortProcessArrival, Option<OwnedSemaphorePermit>);

/// What one short process wrote, in the order read.
pub(crate) enum ClaudeShortProcessArrival {
    /// A stream frame.
    Frame(Box<ClaudeStreamFrame>),
    /// A request it waits on, or its withdrawal of one.
    Request(ClaudeInboundRequestEvent),
    /// The stream exceeded its pending output limit. No further arrivals follow.
    Overflow(ClaudeLaunchError),
    /// Its end.
    Exit,
}

/// Hands each arrival of a short process to the one reading it, until that reader is gone.
pub(crate) struct ForwardedArrivals {
    commands: Option<Arc<ClaudeCommands>>,
    mode: Option<(Arc<ClaudePermissionModeRecord>, ProviderAccountId)>,
    sender: mpsc::Sender<ClaudeShortProcessMessage>,
    output: ClaudeProcessOutput,
    bytes: Arc<Semaphore>,
    // The sole stdout reader admits and hands off one arrival at a time.
    admitted: std::sync::Mutex<Option<OwnedSemaphorePermit>>,
}

/// A short process and what it writes.
pub(crate) struct ClaudeShortProcess {
    /// The process.
    pub(crate) process: Arc<ClaudeCodeProcess>,
    /// What it writes, in order; one reader at a time.
    pub(crate) arrivals: Mutex<mpsc::Receiver<ClaudeShortProcessMessage>>,
}

// The members of an `initialize` reply's `account` the sign-in probe reads.
#[derive(Deserialize)]
struct InitializeAccount {
    #[serde(default)]
    account: Option<AccountSources>,
}

// A claude.ai subscriber's reply names its subscription in place of a token source.
#[derive(Deserialize)]
struct AccountSources {
    #[serde(rename = "tokenSource", default)]
    token_source: Option<Value>,
    #[serde(rename = "apiKeySource", default)]
    api_key_source: Option<Value>,
    #[serde(
        rename = "subscriptionType",
        default,
        deserialize_with = "read_is_non_empty_text"
    )]
    subscription: bool,
    #[serde(default, deserialize_with = "read_lenient")]
    email: Option<String>,
}

/// How an `initialize` reply's account says a process is signed in: the source Claude Code names
/// for its token and for its API key, each `None` where it names none, whether it names a claude.ai
/// subscription, which it names in place of a token source, and who signed in.
#[derive(Default)]
pub(crate) struct ClaudeSignInSources {
    token_source: Option<String>,
    api_key_source: Option<String>,
    has_subscription: bool,
    /// A fresh configuration may first learn the account's name from this reply.
    pub(crate) email: Option<FreeFormText<PROVIDER_ACCOUNT_EMAIL_MAX_LEN>>,
}

impl ForwardedArrivals {
    /// A listener forwarding to the receiver it comes with.
    pub(crate) fn open() -> (Arc<Self>, mpsc::Receiver<ClaudeShortProcessMessage>) {
        Self::for_output(ClaudeProcessOutput::OrderedStream, None, None)
    }

    pub(super) fn for_output(
        output: ClaudeProcessOutput,
        commands: Option<Arc<ClaudeCommands>>,
        mode: Option<(Arc<ClaudePermissionModeRecord>, ProviderAccountId)>,
    ) -> (Arc<Self>, mpsc::Receiver<ClaudeShortProcessMessage>) {
        // One extra slot for the terminal overflow or exit, even when the stream is full.
        let (sender, mut arrivals) = mpsc::channel(SHORT_PROCESS_PENDING_LIMIT + 1);
        if output == ClaudeProcessOutput::ControlReplies {
            arrivals.close();
        }
        let forwarded = Self {
            commands,
            mode,
            sender,
            output,
            bytes: Arc::new(Semaphore::new(CLAUDE_OUTPUT_LINE_MAX_BYTES)),
            admitted: std::sync::Mutex::default(),
        };
        (Arc::new(forwarded), arrivals)
    }

    // A reader can finish between selecting the output and handing it the next arrival.
    fn forward(&self, arrival: ClaudeShortProcessArrival) {
        let bytes = lock(&self.admitted).take();
        if self.sender.try_send((arrival, bytes)).is_err() {
            tracing::debug!(
                "a short Claude Code process wrote after its reads ended; its later output is \
                 dropped"
            );
        }
    }
}

impl ClaudeProcessListener for ForwardedArrivals {
    fn output(&self) -> ClaudeProcessOutput {
        if self.sender.is_closed() {
            ClaudeProcessOutput::ControlReplies
        } else {
            self.output
        }
    }

    fn admit_arrival(
        &self,
        bytes: usize,
        requests: &mut dyn ExactSizeIterator<Item = &String>,
        hooks: &HashSet<String>,
    ) -> ControlFlow<()> {
        if self.sender.capacity() > 1
            && requests.len() + hooks.len() <= SHORT_PROCESS_PENDING_LIMIT
            && let Ok(count) = u32::try_from(bytes)
            && let Ok(permit) = Arc::clone(&self.bytes).try_acquire_many_owned(count)
            && requests
                .map(String::len)
                .chain(hooks.iter().map(String::len))
                .fold(0, usize::saturating_add)
                <= self.bytes.available_permits()
        {
            *lock(&self.admitted) = Some(permit);
            return ControlFlow::Continue(());
        }
        if self.sender.is_closed() {
            return ControlFlow::Continue(());
        }
        self.bytes.close();
        self.forward(ClaudeShortProcessArrival::Overflow(
            ClaudeLaunchError::Unanswered {
                what: "the short read before its pending output limit was reached".to_owned(),
            },
        ));
        ControlFlow::Break(())
    }

    fn note_permission_mode(&self, word: &str, kind: &str) {
        if let Some((mode, account)) = &self.mode {
            mode.note_report(word, kind, account);
        }
    }

    fn observe_answer(&self, subtype: ClaudeControlSubtype, answer: &mut ClaudeControlAnswer) {
        if subtype == ClaudeControlSubtype::SetPermissionMode
            && let Some((mode, _)) = &self.mode
        {
            answer.permission_reports = Some(mode.report_changes());
        }
    }

    fn commands(&self) -> Option<Arc<ClaudeCommands>> {
        self.commands.clone()
    }

    fn take_frame(&self, frame: ClaudeStreamFrame) {
        self.forward(ClaudeShortProcessArrival::Frame(Box::new(frame)));
    }

    fn take_request(&self, event: ClaudeInboundRequestEvent) {
        self.forward(ClaudeShortProcessArrival::Request(event));
    }

    fn take_exit(&self, _end: ClaudeProcessEnd) {
        if !self.bytes.is_closed() && !self.sender.is_closed() {
            self.forward(ClaudeShortProcessArrival::Exit);
        }
    }

    fn is_turn_ending(&self, _frame: &ClaudeStreamFrame) -> bool {
        true
    }
}

impl ClaudeProcessLauncher {
    /// Compose a tool-free read. Fail if the selected distribution cannot report its MCP policy.
    pub(crate) async fn compose_isolated_read_arguments(
        &self,
        executable: &ResolvedProviderExecutable,
        model: Option<&str>,
    ) -> Result<Vec<String>, DriverError> {
        let managed = self.has_managed_mcp_file(executable).await?;
        Ok(isolated_read_arguments(managed, model))
    }

    /// Make the empty folder and check policy in one request. Fail if the guest cannot answer
    /// or the folder cannot be made.
    pub(crate) async fn prepare_control_read(
        &self,
        executable: &ResolvedProviderExecutable,
    ) -> Result<(PathBuf, bool), ClaudeLaunchError> {
        if let Some(guest) = &executable.guest {
            return Ok(Request::PrepareControlRead
                .send(&self.spawner, guest)
                .await?);
        }
        Ok((
            self.control_only_folder().await?,
            self.has_managed_mcp_file(executable).await?,
        ))
    }

    /// Create the empty folder for a subsequent turn. Fail if its target cannot prepare it.
    pub(crate) async fn control_folder_for(
        &self,
        guest: Option<&sidekicks_provider::wsl::GuestHome>,
    ) -> Result<PathBuf, ClaudeLaunchError> {
        let Some(guest) = guest else {
            return self.control_only_folder().await;
        };
        Ok(Request::ControlFolder.send(&self.spawner, guest).await?)
    }
}

/// Create the control folder under the distribution's verified data root or return the I/O error.
pub(crate) async fn prepare_guest_control_folder(data: &Path) -> std::io::Result<PathBuf> {
    let folder = super::CLAUDE_CONTROL_ONLY_FOLDER
        .iter()
        .fold(data.to_owned(), |path, name| path.join(name));
    tokio::fs::create_dir_all(&folder).await?;
    Ok(folder)
}

/// Compose a read after its working folder and MCP policy have been resolved together.
pub(crate) fn isolated_read_arguments(managed: bool, model: Option<&str>) -> Vec<String> {
    let mut arguments = compose_claude_control_only_arguments(model);
    isolate_tools(managed, &mut arguments);
    arguments
}

fn isolate_tools(managed: bool, arguments: &mut Vec<String>) {
    arguments.extend(NO_BUILT_IN_TOOLS.map(str::to_owned));
    arguments.extend(NO_MCP_TOOLS.map(str::to_owned));
    if let Some(flag) = strict_mcp_argument(managed) {
        arguments.push(flag.to_owned());
    }
}

/// Restrict discovery only where Claude Code accepts the flag.
pub(crate) fn strict_mcp_argument(managed: bool) -> Option<&'static str> {
    (!managed).then_some(CLAUDE_NO_MCP_SERVERS)
}

impl ClaudeShortProcess {
    /// Starts `executable` with `arguments` in `working_folder`, under `provider_account_id`'s
    /// account where given. A probe keeps its original folders and uses a supplied token before
    /// the account's sealed one. Only control replies are read. The person's hooks are off.
    /// Fails as the launcher's start does.
    pub(crate) async fn start(
        launcher: &ClaudeProcessLauncher,
        executable: &ResolvedProviderExecutable,
        arguments: Vec<String>,
        working_folder: PathBuf,
        provider_account_id: Option<ProviderAccountId>,
        token: Option<ClaudeLaunchToken>,
        pack: Option<&sidekicks_provider::driver::session_pack::SkillPack>,
    ) -> Result<Self, ClaudeLaunchError> {
        let launch = Self::compose_launch(
            executable,
            arguments,
            working_folder,
            provider_account_id,
            token,
            pack,
            ClaudePermissionMode::Default,
        );
        Self::open(launcher, launch, ClaudeProcessOutput::ControlReplies).await
    }

    /// Prepare a short process in the requested mode, including its probe folders and any
    /// supplied token, before choosing how to read its output.
    pub(crate) fn compose_launch(
        executable: &ResolvedProviderExecutable,
        mut arguments: Vec<String>,
        working_folder: PathBuf,
        provider_account_id: Option<ProviderAccountId>,
        token: Option<ClaudeLaunchToken>,
        pack: Option<&sidekicks_provider::driver::session_pack::SkillPack>,
        mode: ClaudePermissionMode,
    ) -> ClaudeProcessLaunch {
        let mut settings = ClaudeSpawnSettings::short_process();
        if let Some(pack) = pack {
            crate::session_pack::apply_pack(pack, &mut arguments, &mut settings);
        }
        Self::in_mode(
            ClaudeProcessLaunch {
                lifetime: ClaudeProcessLifetime::Short,
                guest: executable.guest.clone(),
                start: executable.start.clone(),
                arguments,
                settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
                project_tool_servers: None,
                environment: executable.environment.clone(),
                working_folder,
                provider_session_id: mint_uuid_v7().to_string(),
                account: ClaudeProcessAccount::new(provider_account_id),
                token,
                telemetry_target: None,
            },
            mode,
        )
    }

    /// Resumes a conversation with saving on, tools and personal hooks off. Fails if policy
    /// cannot be checked or the process cannot start.
    pub(super) async fn resume(
        launcher: &ClaudeProcessLauncher,
        executable: &ResolvedProviderExecutable,
        working_folder: PathBuf,
        provider_session_id: String,
        token: ClaudeLaunchToken,
    ) -> Result<Self, ClaudeLaunchError> {
        let mut arguments: Vec<String> = CLAUDE_SHORT_PROCESS_ARGUMENTS.map(str::to_owned).into();
        isolate_tools(
            launcher.has_managed_mcp_file(executable).await?,
            &mut arguments,
        );
        arguments.extend(["--resume".to_owned(), provider_session_id.clone()]);
        let launch = ClaudeProcessLaunch {
            lifetime: ClaudeProcessLifetime::Short,
            guest: executable.guest.clone(),
            start: executable.start.clone(),
            arguments,
            settings: ClaudeLaunchSettings::Daemon(Box::new(ClaudeSpawnSettings::short_process())),
            project_tool_servers: None,
            environment: executable.environment.clone(),
            working_folder,
            provider_session_id,
            account: ClaudeProcessAccount::new(None),
            token: Some(token),
            telemetry_target: None,
        };
        Self::launch(launcher, launch).await
    }

    /// Start a control read in Claude Code's default permission mode, regardless of the
    /// home's settings. Fails as the launcher's start does.
    pub(crate) async fn launch(
        launcher: &ClaudeProcessLauncher,
        launch: ClaudeProcessLaunch,
    ) -> Result<Self, ClaudeLaunchError> {
        Self::open(
            launcher,
            Self::in_mode(launch, ClaudePermissionMode::Default),
            ClaudeProcessOutput::ControlReplies,
        )
        .await
    }

    fn in_mode(mut launch: ClaudeProcessLaunch, mode: ClaudePermissionMode) -> ClaudeProcessLaunch {
        launch.arguments.extend([
            "--permission-mode".to_owned(),
            <&str>::from(mode).to_owned(),
        ]);
        launch
    }

    /// Start the prepared launch with the output its caller consumes. Propagate launch failures.
    pub(crate) async fn open(
        launcher: &ClaudeProcessLauncher,
        launch: ClaudeProcessLaunch,
        output: ClaudeProcessOutput,
    ) -> Result<Self, ClaudeLaunchError> {
        Self::open_with_commands(launcher, launch, output, None).await
    }

    /// The settings reader also checks for withdrawals up to the local command write.
    pub(super) async fn open_with_commands(
        launcher: &ClaudeProcessLauncher,
        launch: ClaudeProcessLaunch,
        output: ClaudeProcessOutput,
        commands: Option<Arc<ClaudeCommands>>,
    ) -> Result<Self, ClaudeLaunchError> {
        let (listener, arrivals) = ForwardedArrivals::for_output(output, commands, None);
        let process = launcher.start(launch, listener, None).await?;
        Ok(Self {
            process,
            arrivals: Mutex::new(arrivals),
        })
    }

    /// Sends `initialize` and answers its reply. Fails as `send_initialize` does.
    pub(crate) async fn initialize(&self) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
        Ok(self
            .process
            .send_initialize(ClaudeControlRequest::bare_initialize())
            .await?
            .response)
    }

    /// Read settings and any dependent answer on this same process. A failed or canceled read
    /// stops the process even when its caller has already left.
    pub(crate) async fn read_settings<T, F>(
        self,
        deadline: tokio::time::Instant,
        inspect: impl FnOnce(ClaudeSettingsReply) -> F + Send + 'static,
    ) -> Result<T, ClaudeLaunchError>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let cancel = tokio_util::sync::CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        tokio::spawn(async move {
            let read = async {
                self.initialize().await?;
                let answer = self
                    .process
                    .send_control_request(ClaudeControlRequest::GetSettings {})
                    .await?;
                let settings = ClaudeSettingsReply::read(answer.response.as_deref());
                Ok(inspect(settings).await)
            };
            let answer = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(ClaudeLaunchError::Stopping),
                answer = tokio::time::timeout_at(deadline, read) => {
                    answer.unwrap_or_else(|_| Err(ClaudeLaunchError::Unanswered {
                        what: "the settings read".to_owned(),
                    }))
                }
            };
            if answer.is_ok() {
                tokio::select! {
                    () = cancel.cancelled() => self.process.terminate().await,
                    () = self.process.stop(CLAUDE_REQUEST_DEADLINE, Some(deadline)) => {}
                }
            } else {
                self.process.terminate().await;
            }
            answer
        })
        .await
        .map_err(|error| ClaudeLaunchError::Spawn(std::io::Error::other(error)))?
    }

    /// Ends ordered reads, including after a control request failed. Report a queued overflow
    /// in preference to the process exit it caused.
    pub(super) async fn finish_arrivals(&self) -> Result<(), ClaudeLaunchError> {
        let mut arrivals = self.arrivals.lock().await;
        arrivals.close();
        while let Ok((arrival, _)) = arrivals.try_recv() {
            if let ClaudeShortProcessArrival::Overflow(error) = arrival {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Closes the process as a session closes: its input closed, then stopped past the request
    /// deadline.
    pub(crate) async fn close(self) {
        drop(self.arrivals);
        self.process.close().await;
    }
}

/// A process's settings alone omit the memory switch set in a settings file's environment.
/// Ask the dialog in the same home and folder before any agent's instructions are assembled.
/// This process has no conversation, hooks, user input or model turn.
pub(super) async fn read_launch_memory(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    legs: &crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs,
    model: Option<&str>,
) -> Result<crate::session::memory::ClaudeMemoryLaunch, ClaudeLaunchError> {
    let deadline = tokio::time::Instant::now() + CLAUDE_REQUEST_DEADLINE;
    let session_id = legs.session_id;
    let mut settings = ClaudeSpawnSettings::short_process();
    settings.auto_memory_enabled = legs.auto_memory;
    let arguments = launcher
        .compose_isolated_read_arguments(executable, model)
        .await?;
    let short = ClaudeShortProcess::launch(
        launcher,
        ClaudeProcessLaunch {
            lifetime: ClaudeProcessLifetime::Short,
            guest: executable.guest.clone(),
            start: executable.start.clone(),
            arguments,
            settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
            project_tool_servers: None,
            environment: executable.environment.clone(),
            working_folder: legs.working_directory.clone(),
            provider_session_id: mint_uuid_v7().to_string(),
            account: ClaudeProcessAccount::new(Some(legs.payer.id.clone())),
            token: Some(legs.payer.launch_token()),
            telemetry_target: None,
        },
    )
    .await?;
    let config = legs.default_project_home();
    let process = Arc::clone(&short.process);
    short
        .read_settings(deadline, move |settings| async move {
            let (_, memory) =
                ClaudeMemoryAnswer::from_settings(&*process, session_id, &settings).await;
            memory.launch(config.as_deref())
        })
        .await
}

/// Reads the context usage of the process behind `channel`, a short process or a session's live
/// one; `None` where Claude Code refused the read, which a build without it does, so no window is
/// ever guessed. Fails as any other request does.
pub(crate) async fn read_claude_context_usage(
    channel: &dyn ClaudeProcessChannel,
) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
    match request_claude_context_usage(channel).await {
        Err(ClaudeSessionError::ControlRequestRefused { .. }) => Ok(None),
        result => result,
    }
}

/// The command line of a process that keeps nothing, on `model` where given.
pub(crate) fn compose_claude_control_only_arguments(model: Option<&str>) -> Vec<String> {
    let mut arguments: Vec<String> = CLAUDE_CONTROL_ONLY_ARGUMENTS.map(str::to_owned).into();
    crate::spawn::arguments::add_model_arguments(&mut arguments, model, None);
    arguments
}

impl ClaudeSignInSources {
    /// The source of the process's sign-in token, where it names one other than `none`, Claude
    /// Code's word for no token.
    pub(crate) fn token_source(&self) -> Option<&str> {
        self.token_source
            .as_deref()
            .filter(|source| *source != CLAUDE_NO_SIGN_IN_SOURCE)
    }

    /// The source of the process's API key, where it names one other than `none`.
    pub(crate) fn api_key_source(&self) -> Option<&str> {
        self.api_key_source
            .as_deref()
            .filter(|source| *source != CLAUDE_NO_SIGN_IN_SOURCE)
    }

    /// Whether the reply named a claude.ai subscription.
    pub(crate) fn has_subscription(&self) -> bool {
        self.has_subscription
    }
}

/// Brings a process up on the executable's home with nothing kept, under `provider_account_id`'s
/// account where given and handed `token` as [`ClaudeShortProcess::start`] hands it, and answers
/// the sign-in sources its `initialize` reply's account names, a claude.ai subscription among them,
/// a blank one read as unnamed and a reply naming no account as signed out. Fails as the start or
/// `initialize` does, and with `InitializeUnreadable` where the reply cannot be read.
pub(crate) async fn probe_claude_sign_in(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    provider_account_id: Option<ProviderAccountId>,
    token: ClaudeLaunchToken,
) -> Result<ClaudeSignInSources, ClaudeLaunchError> {
    let (working_folder, managed) = launcher.prepare_control_read(executable).await?;
    let short = ClaudeShortProcess::start(
        launcher,
        executable,
        isolated_read_arguments(managed, None),
        working_folder,
        provider_account_id,
        Some(token),
        None,
    )
    .await?;
    let reply = short.initialize().await;
    short.close().await;
    read_sign_in_sources(reply?)
}

/// Takes the provider's account fields without reading a credential.
pub(crate) fn read_sign_in_sources(
    reply: Option<Box<RawValue>>,
) -> Result<ClaudeSignInSources, ClaudeLaunchError> {
    let sources = reply
        .map(|reply| serde_json::from_str::<InitializeAccount>(reply.get()))
        .transpose()
        .map_err(ClaudeLaunchError::InitializeUnreadable)?
        .and_then(|reply| reply.account);
    let named = |source: Option<Value>| {
        source.and_then(|source| {
            source
                .as_str()
                .filter(|source| !source.is_empty())
                .map(str::to_owned)
        })
    };
    Ok(sources.map_or_default(|sources| ClaudeSignInSources {
        token_source: named(sources.token_source),
        api_key_source: named(sources.api_key_source),
        has_subscription: sources.subscription,
        email: sources
            .email
            .and_then(|email| FreeFormText::new(email).ok()),
    }))
}

/// Reads the model catalog from a process that keeps nothing on `provider_account_id`'s account:
/// only the picker asks for the full list, and only a draft needs settings in its own folder.
/// Fails as the start or a request does.
pub(crate) async fn read_claude_model_catalog(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    provider_account_id: ProviderAccountId,
    request: ClaudeCatalogRead,
) -> Result<ClaudeModelCatalogReading, ClaudeLaunchError> {
    let (working_folder, managed) = if let ClaudeCatalogRead::Draft {
        folder: Some(folder),
        ..
    } = &request
    {
        (
            folder.clone(),
            launcher.has_managed_mcp_file(executable).await?,
        )
    } else {
        launcher.prepare_control_read(executable).await?
    };
    let model = match &request {
        ClaudeCatalogRead::Draft { model, .. } => model.as_ref(),
        ClaudeCatalogRead::Window(model) => Some(model),
        ClaudeCatalogRead::Initialize | ClaudeCatalogRead::Models => None,
    };
    let arguments = isolated_read_arguments(managed, model.map(FreeFormText::as_str));
    // No permission-mode flag. The catalog needs Claude Code's own starting mode. Only
    // an explicit sandbox refusal warrants another process to recover the catalog.
    let mut sandbox = if supports_claude_sandbox(executable.guest.is_some()) {
        SandboxReadiness::Ready
    } else {
        SandboxReadiness::Unsupported
    };
    let (short, initialize) = loop {
        let required = matches!(sandbox, SandboxReadiness::Ready);
        let settings = if required {
            ClaudeSpawnSettings::model_catalog()
        } else {
            ClaudeSpawnSettings::short_process()
        };
        let short = ClaudeShortProcess::open(
            launcher,
            ClaudeProcessLaunch {
                lifetime: ClaudeProcessLifetime::Short,
                guest: executable.guest.clone(),
                start: executable.start.clone(),
                arguments: arguments.clone(),
                settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
                project_tool_servers: None,
                environment: executable.environment.clone(),
                working_folder: working_folder.clone(),
                provider_session_id: mint_uuid_v7().to_string(),
                account: ClaudeProcessAccount::new(Some(provider_account_id.clone())),
                token: None,
                telemetry_target: None,
            },
            ClaudeProcessOutput::ControlReplies,
        )
        .await?;
        match short.initialize().await {
            Ok(initialize) => break (short, initialize),
            Err(error) => {
                short.process.close().await;
                match error {
                    ClaudeSessionError::SandboxUnavailable { reason, .. } if required => {
                        sandbox = SandboxReadiness::Refused(reason);
                    }
                    error => return Err(error.into()),
                }
            }
        }
    };
    let read = async {
        Ok::<_, ClaudeSessionError>(ClaudeModelCatalogReading {
            sandbox,
            initialize,
            models: if matches!(request, ClaudeCatalogRead::Models) {
                short
                    .process
                    .send_control_request(ClaudeControlRequest::ListModels {})
                    .await?
                    .response
            } else {
                None
            },
            context_usage: match &request {
                ClaudeCatalogRead::Initialize => None,
                // Only an unpicked draft needs this reply to identify the model.
                ClaudeCatalogRead::Draft { model: None, .. } => {
                    request_claude_context_usage(&*short.process).await?
                }
                ClaudeCatalogRead::Draft { model: Some(_), .. }
                | ClaudeCatalogRead::Window(_)
                | ClaudeCatalogRead::Models => read_claude_context_usage(&*short.process).await?,
            },
            settings: if matches!(request, ClaudeCatalogRead::Draft { .. }) {
                let answer = short
                    .process
                    .send_control_request(ClaudeControlRequest::GetSettings {})
                    .await?;
                Some(ClaudeSettingsReply::read(answer.response.as_deref()))
            } else {
                None
            },
        })
    }
    .await;
    short.process.close().await;
    read.map_err(Into::into)
}
