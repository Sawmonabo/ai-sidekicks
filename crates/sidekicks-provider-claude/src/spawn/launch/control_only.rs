//! The Claude Code processes that keep nothing: brought up only to answer control requests, with
//! no hooks and no conversation kept, for the sign-in probe, the model catalog and the build's
//! version, an account's MCP servers and the MCP server probe, each in the daemon's own empty
//! folder unless a read needs another. Each is closed once its reads are done, as a session closes.
//! A stopped conversation's rename starts the same short process, resuming that conversation.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_ACCOUNT_EMAIL_MAX_LEN, ProviderAccountId,
};
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::inspector::SessionAutoMemoryReading;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::{SubagentDefinition, SubagentPolicy};
use sidekicks_provider::lenient_json::{read_is_non_empty_text, read_lenient};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};

use crate::hooks::registration::compose_claude_initialize_request;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeCodeProcess, ClaudeLaunchToken, ClaudeProcessEnd,
    ClaudeProcessLaunch, ClaudeProcessListener, ClaudeProcessOutput, ClaudeStreamFrame,
};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeContextUsageDetail, ClaudeControlRequest, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::session::transport::readings::{ClaudeCatalogRead, ClaudeModelCatalogReading};
use crate::spawn::arguments::CLAUDE_NO_MCP_SERVERS;
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::spawn::settings::{ClaudeLaunchSettings, ClaudeSpawnSettings};

/// The command line every short process starts with: stream-json both ways, each frame written.
pub(crate) const CLAUDE_SHORT_PROCESS_ARGUMENTS: [&str; 6] = [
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
        Self::for_output(ClaudeProcessOutput::OrderedStream)
    }

    fn for_output(
        output: ClaudeProcessOutput,
    ) -> (Arc<Self>, mpsc::Receiver<ClaudeShortProcessMessage>) {
        // One extra slot for the terminal overflow or exit, even when the stream is full.
        let (sender, mut arrivals) = mpsc::channel(SHORT_PROCESS_PENDING_LIMIT + 1);
        if output == ClaudeProcessOutput::ControlReplies {
            arrivals.close();
        }
        let forwarded = Self {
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

/// Initializes a short process with its helper definitions and no in-process tool server.
pub(crate) fn compose_claude_short_initialize_request(
    definitions: &[SubagentDefinition],
) -> ClaudeControlRequest {
    let offered = SubagentPolicy::Enabled {
        helpers_at_once: None,
        helper_depth: None,
        definitions: definitions.to_vec(),
    };
    compose_claude_initialize_request(Some(&offered), &[], Vec::new(), false)
}

impl ClaudeProcessLauncher {
    /// Creates the empty working folder where the executable runs, in its path spelling.
    pub(crate) async fn control_folder_for(
        &self,
        guest: Option<&sidekicks_provider::wsl::GuestHome>,
    ) -> Result<PathBuf, ClaudeLaunchError> {
        let Some(guest) = guest else {
            return self.control_only_folder().await;
        };
        let folder = super::CLAUDE_CONTROL_ONLY_FOLDER
            .iter()
            .fold(guest.data.clone(), |path, name| path.join(name));
        let folder = PathBuf::from(sidekicks_platforms::PathRules::NATIVE.posix_form(&folder));
        tokio::fs::create_dir_all(guest.host_path(&folder))
            .await
            .map_err(ClaudeLaunchError::ControlOnlyFolder)?;
        Ok(folder)
    }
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
        );
        Self::open(launcher, launch, ClaudeProcessOutput::ControlReplies).await
    }

    /// Prepare a short process in default mode, including its probe folders and any
    /// supplied token, before choosing how to read its output.
    pub(crate) fn compose_launch(
        executable: &ResolvedProviderExecutable,
        mut arguments: Vec<String>,
        working_folder: PathBuf,
        provider_account_id: Option<ProviderAccountId>,
        token: Option<ClaudeLaunchToken>,
        pack: Option<&sidekicks_provider::driver::session_pack::SkillPack>,
    ) -> ClaudeProcessLaunch {
        let mut settings = ClaudeSpawnSettings::short_process();
        if let Some(pack) = pack {
            crate::session_pack::apply_pack(pack, &mut arguments, &mut settings);
        }
        Self::in_default_mode(ClaudeProcessLaunch {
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
        })
    }

    /// Starts `executable` with `arguments` in `working_folder`, resuming the conversation
    /// `provider_session_id`, which names the process in its diagnostics, with a short process's
    /// settings and every hook of the person's off. It reads no account's sealed token, since
    /// Claude Code answers a resumed conversation's requests without a sign-in. Fails as the
    /// launcher's start does.
    pub(crate) async fn resume(
        launcher: &ClaudeProcessLauncher,
        executable: &ResolvedProviderExecutable,
        mut arguments: Vec<String>,
        working_folder: PathBuf,
        provider_session_id: String,
        token: ClaudeLaunchToken,
    ) -> Result<Self, ClaudeLaunchError> {
        arguments.extend(["--resume".to_owned(), provider_session_id.clone()]);
        let launch = ClaudeProcessLaunch {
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
            Self::in_default_mode(launch),
            ClaudeProcessOutput::ControlReplies,
        )
        .await
    }

    fn in_default_mode(mut launch: ClaudeProcessLaunch) -> ClaudeProcessLaunch {
        launch.arguments.extend([
            "--permission-mode".to_owned(),
            <&str>::from(ClaudePermissionMode::Default).to_owned(),
        ]);
        launch
    }

    /// Start the prepared launch with the output its caller consumes. Propagate launch failures.
    pub(super) async fn open(
        launcher: &ClaudeProcessLauncher,
        launch: ClaudeProcessLaunch,
        output: ClaudeProcessOutput,
    ) -> Result<Self, ClaudeLaunchError> {
        let (listener, arrivals) = ForwardedArrivals::for_output(output);
        let process = launcher.start(launch, listener, None).await?;
        Ok(Self {
            process,
            arrivals: Mutex::new(arrivals),
        })
    }

    /// Starts a process that keeps nothing in `working_folder`, the daemon's empty folder where
    /// `None`, on `model` and under `provider_account_id`'s account where given, handed `token`
    /// as [`Self::start`] hands it. Fails as the launcher's start does.
    pub(crate) async fn start_control_only(
        launcher: &ClaudeProcessLauncher,
        executable: &ResolvedProviderExecutable,
        working_folder: Option<PathBuf>,
        model: Option<&str>,
        provider_account_id: Option<ProviderAccountId>,
        token: Option<ClaudeLaunchToken>,
    ) -> Result<Self, ClaudeLaunchError> {
        let working_folder = match working_folder {
            Some(folder) => folder,
            None => {
                launcher
                    .control_folder_for(executable.guest.as_deref())
                    .await?
            }
        };
        Self::start(
            launcher,
            executable,
            compose_claude_control_only_arguments(model),
            working_folder,
            provider_account_id,
            token,
            None,
        )
        .await
    }

    /// Sends `initialize` and answers its reply. Fails as `send_initialize` does.
    pub(crate) async fn initialize(&self) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
        self.initialize_offering(&[]).await
    }

    /// Sends `initialize` offering `definitions` as the process's agents, beside the ones it finds
    /// on disk, and answers its reply. Fails as `send_initialize` does.
    pub(crate) async fn initialize_offering(
        &self,
        definitions: &[SubagentDefinition],
    ) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
        Ok(self
            .process
            .send_initialize(compose_claude_short_initialize_request(definitions))
            .await?
            .response)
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
pub(super) async fn read_agent_memory_switch(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    working_folder: PathBuf,
    switch: Option<bool>,
    has_managed_mcp_file: bool,
) -> Result<bool, ClaudeLaunchError> {
    let deadline = tokio::time::Instant::now() + CLAUDE_REQUEST_DEADLINE;
    let mut settings = ClaudeSpawnSettings::short_process();
    settings.auto_memory_enabled = switch;
    let mut arguments: Vec<_> = CLAUDE_CONTROL_ONLY_ARGUMENTS
        .into_iter()
        .chain(["--tools", ""])
        .map(str::to_owned)
        .collect();
    if !has_managed_mcp_file {
        arguments.push(CLAUDE_NO_MCP_SERVERS.to_owned());
    }
    let short = ClaudeShortProcess::launch(
        launcher,
        ClaudeProcessLaunch {
            guest: executable.guest.clone(),
            start: executable.start.clone(),
            arguments,
            settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
            project_tool_servers: None,
            environment: executable.environment.clone(),
            working_folder,
            provider_session_id: mint_uuid_v7().to_string(),
            account: ClaudeProcessAccount::new(None),
            token: None,
            telemetry_target: None,
        },
    )
    .await?;
    // Keep the close alive even if a canceled start drops its caller.
    let cancel = tokio_util::sync::CancellationToken::new();
    let _cancel = cancel.clone().drop_guard();
    tokio::spawn(async move {
        let read=async {
            short.process.send_initialize(ClaudeControlRequest::bare_initialize()).await?;
            let reply=short.process.send_control_request(ClaudeControlRequest::GetMemoryDialog{}).await?;
            match crate::session::memory::read_claude_memory_dialog(reply.response.as_deref()) {
                SessionAutoMemoryReading::Read { enabled, .. }=> Ok(enabled),
                SessionAutoMemoryReading::Unread{..}|SessionAutoMemoryReading::ListedAtNextStart{..}=>
                    Err(ClaudeLaunchError::Unanswered{what:"the Auto memory switch".to_owned()}),
            }
        };
        let answer=tokio::select! {
            ()=cancel.cancelled()=>Err(ClaudeLaunchError::Stopping),
            answer=tokio::time::timeout_at(deadline,read)=>answer.unwrap_or_else(|_|Err(ClaudeLaunchError::Unanswered{what:"the memory dialog".to_owned()})),
        };
        if answer.is_ok(){
            short.process.stop(CLAUDE_REQUEST_DEADLINE,Some(deadline)).await;
        }else{
            short.process.terminate().await;
        }
        answer
    }).await.map_err(|error|ClaudeLaunchError::Spawn(std::io::Error::other(error)))?
}

/// Reads the context usage of the process behind `channel`, a short process or a session's live
/// one; `None` where Claude Code refused the read, which a build without it does, so no window is
/// ever guessed. Fails as any other request does.
pub(crate) async fn read_claude_context_usage(
    channel: &dyn ClaudeProcessChannel,
) -> Result<Option<Box<RawValue>>, ClaudeSessionError> {
    match channel
        .send_control_request(ClaudeControlRequest::GetContextUsage {
            detail: ClaudeContextUsageDetail::Summary,
        })
        .await
    {
        Ok(answer) => Ok(answer.response),
        Err(ClaudeSessionError::ControlRequestRefused { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The command line of a process that keeps nothing, on `model` where given.
pub(crate) fn compose_claude_control_only_arguments(model: Option<&str>) -> Vec<String> {
    let mut arguments: Vec<String> = CLAUDE_CONTROL_ONLY_ARGUMENTS.map(str::to_owned).into();
    if let Some(model) = model {
        arguments.extend(["--model".to_owned(), model.to_owned()]);
    }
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
    let short = ClaudeShortProcess::start_control_only(
        launcher,
        executable,
        None,
        None,
        provider_account_id,
        Some(token),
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

/// Controls for reading models and settings in a project without launching its MCP servers.
pub(crate) fn compose_claude_catalog_arguments(model: Option<&str>) -> Vec<String> {
    let mut arguments = compose_claude_control_only_arguments(model);
    arguments.push("--strict-mcp-config".to_owned());
    arguments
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
    let working_folder = if let ClaudeCatalogRead::Draft {
        folder: Some(folder),
        ..
    } = &request
    {
        folder.clone()
    } else {
        launcher
            .control_folder_for(executable.guest.as_deref())
            .await?
    };
    let model = match &request {
        ClaudeCatalogRead::Draft { model, .. } => model.as_ref(),
        ClaudeCatalogRead::Window(model) => Some(model),
        ClaudeCatalogRead::Initialize | ClaudeCatalogRead::Models => None,
    };
    let arguments = compose_claude_catalog_arguments(model.map(FreeFormText::as_str));
    // The catalog reads Claude Code's own starting mode, so it sends no permission-mode flag.
    let short = ClaudeShortProcess::open(
        launcher,
        ClaudeProcessLaunch {
            guest: executable.guest.clone(),
            start: executable.start.clone(),
            arguments,
            settings: ClaudeLaunchSettings::Daemon(Box::new(ClaudeSpawnSettings::model_catalog())),
            project_tool_servers: None,
            environment: executable.environment.clone(),
            working_folder,
            provider_session_id: mint_uuid_v7().to_string(),
            account: ClaudeProcessAccount::new(Some(provider_account_id)),
            token: None,
            telemetry_target: None,
        },
        ClaudeProcessOutput::ControlReplies,
    )
    .await?;
    let read = async {
        Ok::<_, ClaudeSessionError>(ClaudeModelCatalogReading {
            sandbox_unavailable_reason: None,
            initialize: short.initialize().await?,
            models: if matches!(request, ClaudeCatalogRead::Models) {
                short
                    .process
                    .send_control_request(ClaudeControlRequest::ListModels {})
                    .await?
                    .response
            } else {
                None
            },
            context_usage: if matches!(request, ClaudeCatalogRead::Initialize) {
                None
            } else {
                read_claude_context_usage(&*short.process).await?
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
    let mut reading = read?;
    let tail = match short.process.exited().await {
        Ok(ProcessExit::Code(exit)) => Some(exit.output_tail),
        Ok(ProcessExit::Signal(exit)) => Some(exit.output_tail),
        Ok(ProcessExit::Silent(_)) => None,
        Err(error) => {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ControlOnlyReadFailed,
                None,
                "the model catalog's exit",
                &*error,
            );
            None
        }
    };
    if let Some(tail) = tail {
        reading.sandbox_unavailable_reason = tail.as_str().lines().find_map(|line| {
            let (_, reason) = line.split_once("Sandbox disabled: ")?;
            FreeFormText::new(reason.trim().to_owned()).ok()
        });
    }
    Ok(reading)
}
