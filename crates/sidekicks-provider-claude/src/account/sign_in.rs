//! Claude Code's own interactive sign-in on one account's home: `claude auth login --claudeai` run
//! on that home's folders, its sign-in address and each wait for a pasted code read from its
//! output, the code the person pastes written to its input and nowhere else, and the status read
//! that names who signed in once it ended. Neither inherits a variable that would sign the process
//! in ahead of the home's own sign-in. Claude Code decides whether a custom host is accepted.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::channel::mpsc as prompt_channel;
use futures::future::BoxFuture;
use memchr::memmem;
use serde::Deserialize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::sanitize_sign_in_failure_reason;
use sidekicks_platforms::{ChildEnd, PathRules};
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::child_ending::ChildEnding;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderSignInEnd, ProviderSignInHandle, ProviderSignInInput, ProviderSignInObservation,
    ProviderSignInStart, read_sign_in_address,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::terminal_text::strip_terminal_controls;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Take};
use tokio::sync::{mpsc, oneshot};

use crate::DESCRIPTOR;
use crate::account::credentials::CUSTOM_SIGN_IN_HOST_VARIABLE;
use crate::account::sign_in::process::{Input, Output, SignInChild, SignInProcess, settle_login};
use crate::account::{ClaudeAccountCommand, ClaudeAccountLegs, CompletedLogin, SIGN_IN_FOLDER};
use crate::session::process::ClaudeLaunchToken;
use crate::session::settings_file::ClaudeSettingsReadError;
use crate::spawn::launch::control_only::{
    CLAUDE_SUBSCRIPTION_SOURCE, ClaudeSignInSources, probe_claude_sign_in,
};
use crate::spawn::one_shot_command::{
    ClaudeCommandInput, compose_claude_subcommand_arguments, compose_claude_subcommand_settings,
    run_claude_one_shot_reply,
};

mod process;

/// The arguments after the Claude Code command that start its claude.ai sign-in.
const CLAUDE_SIGN_IN_ARGUMENTS: [&str; 3] = ["auth", "login", "--claudeai"];

/// The post-login status is a small JSON document. A larger reply falls back to initialize.
const STATUS_OUTPUT_CAP: usize = 64 * 1024;

/// Bound the status command before falling back to the process that fetches the profile.
const STATUS_WAIT: Duration = Duration::from_secs(10);

/// Exact hosts used by Claude Code for subscription sign-in.
const CLAUDE_SIGN_IN_HOSTS: [&str; 2] = ["claude.ai", "claude.com"];

/// Claude Code prints the address after this label, sometimes on the next line.
const VISIT_MARKER: &[u8] = b"If the browser didn't open, visit:";

/// The prompt Claude Code writes, with no line end, once it waits for a pasted code.
const CODE_PROMPT: &[u8] = b"Paste code here if prompted > ";

/// The start of the line Claude Code writes to its error output for a code it refused, after
/// which it waits for another without writing its prompt again.
const REFUSED_CODE_START: &[u8] = b"Invalid code";

/// How long the flow has to write its address before it is stopped.
const ADDRESS_WAIT: Duration = Duration::from_secs(30);

/// How long a sign-in may run before it is stopped as expired; Claude Code names no bound.
const SIGN_IN_BOUND: Duration = Duration::from_mins(15);

/// How long a flow asked to stop has before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The most of one error output line held, far above the refusal line's length; a longer line is
/// read in pieces of this length.
const ERROR_LINE_CAP: u64 = 4 * 1024;

/// How long the error stream is still read once the flow has exited, for the reason it gives.
const ERROR_DRAIN_WAIT: Duration = Duration::from_secs(1);

/// The most output held while the address line is still unread, far above its length.
const ADDRESS_OUTPUT_CAP: usize = 64 * 1024;

/// The bytes one read of the flow's output takes.
const OUTPUT_CHUNK: usize = 4096;

/// The code prompts held for the broker, which reads each at once; a fuller queue already says
/// the flow waits.
const PROMPT_CAPACITY: usize = 4;

/// The inputs held for the flow, a code or a cancel, each answered before the next.
const INPUT_CAPACITY: usize = 4;

/// A failed flow's reason, the last line with text Claude Code wrote to its error stream.
type ErrorReason = FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>;

// The profile can be missing on a fresh configuration. The expiration is optional on every build.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginStatus {
    logged_in: bool,
    auth_method: String,
    #[serde(default, deserialize_with = "read_lenient")]
    email: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    login_expires_at: Option<String>,
}

/// The flow's output as read so far, scanned as bytes, never as lines, since the code prompt ends
/// no line.
#[derive(Default)]
struct OutputScan {
    pending: Vec<u8>,
}

// One input to a running flow, each answered on its own channel.
enum FlowInput {
    Code(
        FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
        oneshot::Sender<io::Result<()>>,
    ),
    Cancel(CancelAnswer),
}

// Where a cancel's answer goes.
type CancelAnswer = oneshot::Sender<io::Result<SignInAttemptCancelStatus>>;

// What one turn of the flow's wait saw.
enum FlowEvent {
    Exited(io::Result<bool>),
    Output(io::Result<usize>),
    ErrorLine(io::Result<usize>),
    Input(Option<FlowInput>),
    Written(Input),
    Bound,
    Abandoned,
    KillDue,
}

// A started flow, run to its end on its own task.
struct Flow {
    child: SignInChild,
    input: Option<Input>,
    output: Output,
    errors: Take<BufReader<Output>>,
    ending: ChildEnding,
    scan: OutputScan,
    prompts: prompt_channel::Sender<()>,
    inputs: mpsc::Receiver<FlowInput>,
    end: oneshot::Sender<ProviderSignInEnd>,
}

// The input of one running flow, handed to its task.
struct ClaudeSignInInput {
    inputs: mpsc::Sender<FlowInput>,
}

/// Why Claude Code's sign-in could not start or take its input.
#[derive(Debug, thiserror::Error)]
enum ClaudeSignInError {
    /// The home's scratch folder, where the command runs, could not be made.
    #[error("the folder Claude Code's sign-in runs in could not be made")]
    WorkingFolder(#[source] io::Error),
    /// The person's settings copy in the account's home could not be read.
    #[error("the person's Claude Code settings copy in the account's home could not be read")]
    SettingsCopy(#[source] ClaudeSettingsReadError),
    /// The command could not start.
    #[error("Claude Code's sign-in could not start")]
    Start(#[source] io::Error),
    /// Its output could not be read.
    #[error("Claude Code's sign-in output could not be read")]
    Output(#[source] io::Error),
    /// It ended, or outlived the wait, before writing its sign-in address.
    #[error("Claude Code's sign-in wrote no sign-in address in time")]
    NoAddress,
    /// It wrote an address that is not on Claude Code's own sign-in host.
    #[error("Claude Code's sign-in wrote an address on a host it does not sign in at")]
    AddressRefused,
    /// A caller tried to observe a sign-in that did not finish.
    #[error("no completed Claude Code sign-in was available")]
    NoFinishedSignIn,
    /// The flow has ended and takes no more input.
    #[error("Claude Code's sign-in has ended")]
    Ended,
    /// The code could not be written to the flow's input.
    #[error("the code could not be written to Claude Code's sign-in")]
    CodeUnwritten(#[source] io::Error),
    /// The flow could be neither stopped nor killed, so it still runs.
    #[error("Claude Code's sign-in could not be ended")]
    Unended(#[source] io::Error),
}

/// Returns the provider's verification address and stops the command if no trusted address
/// arrives in time. A distribution leaves opening the page to the client.
pub(super) async fn start_claude_sign_in(
    legs: &ClaudeAccountLegs,
    provider_account_id: ProviderAccountId,
    home: CredentialHome,
    arm: ProviderSignInArm,
    start: &mut ProviderSignInStart,
) -> Result<ProviderSignInHandle, DriverError> {
    let folders = credential_home_folders(Some(&DESCRIPTOR), &home);
    let guest = legs.account_guest().await?;
    folders.verify().await.map_err(crate::lifecycle::internal)?;
    let command = legs
        .sources
        .resolve_isolated_command(guest, &folders, &SIGN_IN_FOLDER)
        .await?;
    command.verify(&legs.sources, &folders).await?;
    let executable = &command.executable;
    let (account_home, working_folder) = legs
        .sources
        .command_folders(executable, &folders)
        .await
        .map_err(ClaudeSignInError::WorkingFolder)?;
    let settings_home = match &executable.guest {
        Some(guest) => guest.host_path(&account_home),
        None => account_home,
    };
    let settings =
        compose_claude_subcommand_settings(&executable.environment, Some(&settings_home))
            .await
            .map_err(ClaudeSignInError::SettingsCopy)?;
    command.verify(&legs.sources, &folders).await?;
    let SignInProcess {
        child,
        input,
        output,
        errors,
        is_browser_opened_by_provider,
    } = match SignInProcess::start(
        &legs.sources.0,
        executable,
        compose_claude_subcommand_arguments(&settings, &CLAUDE_SIGN_IN_ARGUMENTS),
        &working_folder,
        arm,
        command.selection(&folders)?,
        start,
    )
    .await
    {
        Ok(process) => process,
        Err(error) => {
            if start.may_have_launched() {
                start.settle_before_release(settle_login(command).boxed());
            }
            return Err(ClaudeSignInError::Start(error).into());
        }
    };
    let (prompts, code_prompts) = prompt_channel::channel(PROMPT_CAPACITY);
    let (inputs, received) = mpsc::channel(INPUT_CAPACITY);
    let (end, completion) = oneshot::channel();
    let mut flow = Flow {
        child,
        input: Some(input),
        output,
        errors: BufReader::new(errors).take(ERROR_LINE_CAP),
        ending: ChildEnding::new(STOP_GRACE),
        scan: OutputScan::default(),
        prompts,
        inputs: received,
        end,
    };
    let rules = if executable.guest.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let custom = rules
        .environment_value(&executable.environment, CUSTOM_SIGN_IN_HOST_VARIABLE)
        .and_then(|value| url::Url::parse(value).ok());
    let mut hosts = CLAUDE_SIGN_IN_HOSTS.to_vec();
    if let Some(host) = custom.as_ref().and_then(url::Url::host_str) {
        hosts.push(host);
    }
    let address = tokio::select! {
        biased;
        result = flow.read_address() => result.and_then(|line| {
            read_sign_in_address(strip_terminal_controls(&line).trim(), &hosts)
                .ok_or_else(|| sign_in_unavailable(ClaudeSignInError::AddressRefused, None))
        }),
        () = start.cancellation.cancelled() => Err(ClaudeSignInError::Ended.into()),
        () = tokio::time::sleep(ADDRESS_WAIT) => {
            Err(sign_in_unavailable(ClaudeSignInError::NoAddress, None))
        }
    };
    let finished = Arc::clone(&legs.finished_sign_ins);
    let completion = async move {
        let Ok(outcome) = completion.await else {
            return Err(command);
        };
        if outcome == ProviderSignInEnd::Finished {
            lock(&finished).insert(provider_account_id, CompletedLogin { home, command });
        } else if let Some(folder) = command.temporary {
            folder.remove().await;
        }
        Ok(outcome)
    };
    let verification_uri = match address {
        Ok(address) => address,
        Err(error) => {
            // Drain both pipes and wait for the actual exit, including after escalation.
            // The browser may have completed the login before its address reached us.
            if let Err(stop) = flow.child.ask(&mut flow.ending, ChildEnd::Stop) {
                tracing::debug!(
                    error = &stop as &(dyn std::error::Error + 'static),
                    "Claude Code's sign-in could not be asked to stop"
                );
            }
            drop(inputs);
            flow.run().await;
            match completion.await {
                Ok(ProviderSignInEnd::Finished) => start.finished_before_opening(),
                Ok(_) => {}
                Err(command) => start.settle_before_release(settle_login(command).boxed()),
            }
            return Err(error);
        }
    };
    tokio::spawn(flow.run());
    Ok(ProviderSignInHandle {
        verification_uri,
        user_code: None,
        expires_at: None,
        is_browser_opened_by_provider,
        code_prompts: Box::pin(code_prompts),
        input: Box::new(ClaudeSignInInput { inputs }),
        completion: async move {
            match completion.await {
                Ok(outcome) => outcome,
                Err(command) => ProviderSignInEnd::Unconfirmed {
                    stopped: settle_login(command).await.is_ok(),
                },
            }
        }
        .boxed(),
    })
}

/// Reads who signed in through the same build and configuration that completed the flow.
/// A new account is admitted only after the provider identifies it.
pub(super) async fn finish_claude_sign_in(
    legs: &ClaudeAccountLegs,
    provider_account_id: ProviderAccountId,
    home: Option<CredentialHome>,
) -> Result<Option<ProviderSignInObservation>, DriverError> {
    let login = lock(&legs.finished_sign_ins)
        .remove(&provider_account_id)
        .ok_or(ClaudeSignInError::NoFinishedSignIn)?;
    let answer = match home {
        Some(home) if home != login.home => Err(ClaudeSignInError::NoFinishedSignIn.into()),
        Some(home) => read_completed_login(legs, &login.command, &home)
            .await
            .map(Some),
        None => Ok(None),
    };
    if let Some(folder) = login.command.temporary {
        folder.remove().await;
    }
    answer
}

async fn read_completed_login(
    legs: &ClaudeAccountLegs,
    command: &ClaudeAccountCommand,
    home: &CredentialHome,
) -> Result<ProviderSignInObservation, DriverError> {
    let folders = credential_home_folders(Some(&DESCRIPTOR), home);
    command.verify(&legs.sources, &folders).await?;
    let status = tokio::time::timeout(STATUS_WAIT, read_login_status(legs, command, &folders))
        .await
        .ok()
        .flatten();
    command.verify(&legs.sources, &folders).await?;
    let is_authenticated = status.is_some();
    let mut estimate = None;
    if let Some(status) = status {
        estimate = status
            .login_expires_at
            .and_then(|text| WireInstant::try_from(text).ok());
        if let Some(email) = status.email.and_then(|email| FreeFormText::new(email).ok()) {
            let mut observation = ProviderSignInObservation::read_now(
                Some(ProviderAuthMode::OauthSubscription),
                true,
            );
            observation.identity.email = Some(email);
            observation.sign_in_needed_at_estimate = estimate;
            return Ok(observation);
        }
    } else {
        tracing::warn!("Claude Code's login status was unavailable, checking its process instead");
    }
    // A fresh configuration can need its first process to fetch the profile.
    let profile = probe_claude_sign_in(
        &legs.launcher,
        &command.executable,
        None,
        ClaudeLaunchToken::for_probe(command.selection(&folders)?, None),
    )
    .await;
    command.verify(&legs.sources, &folders).await?;
    // A failed profile lookup cannot erase an authenticated status reading.
    let (mode, email) = match profile {
        Ok(sources) => (
            read_claude_sign_in_mode(&sources)
                .or(is_authenticated.then_some(ProviderAuthMode::OauthSubscription)),
            sources.email,
        ),
        Err(_) if is_authenticated => (Some(ProviderAuthMode::OauthSubscription), None),
        Err(error) => return Err(error.into()),
    };
    let mut observation = ProviderSignInObservation::read_now(mode, email.is_some());
    observation.identity.email = email;
    if mode == Some(ProviderAuthMode::OauthSubscription) {
        observation.sign_in_needed_at_estimate = estimate;
    }
    Ok(observation)
}

// Ask for the login's end, never the short-lived access token's expiry. Keep command output
// out of diagnostics because it includes the person's profile.
async fn read_login_status(
    legs: &ClaudeAccountLegs,
    command: &ClaudeAccountCommand,
    folders: &ProviderAccountFolders,
) -> Option<LoginStatus> {
    let executable = &command.executable;
    let (account_home, working_folder) = legs
        .sources
        .command_folders(executable, folders)
        .await
        .ok()?;
    command.verify(&legs.sources, folders).await.ok()?;
    let (ended, reply) = run_claude_one_shot_reply(
        &legs.sources.0.spawner,
        executable,
        &["auth", "status", "--json"],
        Some(&account_home),
        &working_folder,
        STATUS_OUTPUT_CAP,
        ClaudeCommandInput::LoginStatus(command.selection(folders).ok()?),
    )
    .await
    .ok()?;
    let status: LoginStatus = serde_json::from_slice(&reply?).ok()?;
    (ended.is_success() && status.logged_in && status.auth_method == CLAUDE_SUBSCRIPTION_SOURCE)
        .then_some(status)
}

impl From<ClaudeSignInError> for DriverError {
    fn from(error: ClaudeSignInError) -> Self {
        Self::Internal(Box::new(error))
    }
}

// The kind of sign-in the sources name, as `claude auth status` reads them: a claude.ai
// subscription or token is a subscription, a helper's token or key comes from elsewhere, any other
// token is a pasted one, any other named key an API key; `None` is signed out.
fn read_claude_sign_in_mode(sources: &ClaudeSignInSources) -> Option<ProviderAuthMode> {
    if sources.has_subscription() {
        return Some(ProviderAuthMode::OauthSubscription);
    }
    match sources.token_source() {
        Some(CLAUDE_SUBSCRIPTION_SOURCE) => Some(ProviderAuthMode::OauthSubscription),
        Some("apiKeyHelper") => Some(ProviderAuthMode::External),
        Some(_) => Some(ProviderAuthMode::OauthToken),
        None => match sources.api_key_source() {
            Some("apiKeyHelper") => Some(ProviderAuthMode::External),
            Some(_) => Some(ProviderAuthMode::ApiKey),
            None => None,
        },
    }
}

// Reads the flow's output until the address line ended, answering its text without the marker,
// or `None` where the output ended or outgrew its cap first.
async fn read_address_line(
    output: &mut Output,
    scan: &mut OutputScan,
) -> io::Result<Option<Vec<u8>>> {
    let mut chunk = [0_u8; OUTPUT_CHUNK];
    loop {
        if let Some(line) = scan.take_address_line() {
            return Ok(Some(line));
        }
        if scan.pending.len() > ADDRESS_OUTPUT_CAP {
            return Ok(None);
        }
        let read = output.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        scan.pending.extend_from_slice(&chunk[..read]);
    }
}

impl OutputScan {
    // The address line's text once it has ended, the output up to its end taken; else what could
    // still start the marker is kept.
    fn take_address_line(&mut self) -> Option<Vec<u8>> {
        let Some(start) = memmem::find(&self.pending, VISIT_MARKER) else {
            self.keep_tail(VISIT_MARKER.len());
            return None;
        };
        let address = self.pending[start + VISIT_MARKER.len()..].trim_ascii_start();
        let length = memchr::memchr(b'\n', address)?;
        let end = self.pending.len() - address.len() + length;
        let line = address[..length].to_vec();
        self.pending.drain(..=end);
        Some(line)
    }

    // How many code prompts the output read so far holds, each taken.
    fn take_prompts(&mut self) -> usize {
        let mut count = 0;
        while let Some(start) = memmem::find(&self.pending, CODE_PROMPT) {
            self.pending.drain(..start + CODE_PROMPT.len());
            count += 1;
        }
        self.keep_tail(CODE_PROMPT.len());
        count
    }

    // Keeps only the bytes that could still start a `marker_len`-byte marker.
    fn keep_tail(&mut self, marker_len: usize) {
        let keep = marker_len.saturating_sub(1);
        let excess = self.pending.len().saturating_sub(keep);
        self.pending.drain(..excess);
    }
}

fn sign_in_unavailable(error: ClaudeSignInError, reason: Option<ErrorReason>) -> DriverError {
    let detail = reason.map(|reason| {
        sanitize_sign_in_failure_reason(reason.as_str(), PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN)
    });
    provider_failure_refusal(
        &DESCRIPTOR.provider_id(),
        "Claude Code could not start the sign-in",
        RefusalCode::ProviderUnavailable,
        detail.as_deref(),
        error,
    )
    .into()
}

impl Flow {
    // Drain stderr alongside stdout so a provider refusal can never block the address. Nothing
    // from the child reaches a log, and only a scrubbed refusal can leave this driver.
    async fn read_address(&mut self) -> Result<Vec<u8>, DriverError> {
        let mut last_error = None;
        let mut line = Vec::new();
        let mut errors_open = true;
        {
            let address = read_address_line(&mut self.output, &mut self.scan);
            tokio::pin!(address);
            loop {
                tokio::select! {
                    result = &mut address => {
                        if let Some(address) = result.map_err(ClaudeSignInError::Output)? {
                            return Ok(address);
                        }
                        break;
                    }
                    result = self.errors.read_until(b'\n', &mut line), if errors_open => {
                        errors_open = result.map_err(ClaudeSignInError::Output)? != 0;
                        keep_error_line(&line, &mut last_error);
                        line.clear();
                        self.errors.set_limit(ERROR_LINE_CAP);
                    }
                }
            }
        }
        if errors_open {
            self.drain_errors(line, &mut last_error).await;
        }
        Err(sign_in_unavailable(
            ClaudeSignInError::NoAddress,
            last_error,
        ))
    }

    // Reports each wait for a code, writes each code, and stops the flow on a cancel, at its bound
    // or once its handle is dropped. The exit result determines whether Stop won
    // the race. A missing exit after escalation leaves the outcome unconfirmed.
    async fn run(mut self) {
        self.report_prompts();
        let bound = tokio::time::sleep(SIGN_IN_BOUND);
        tokio::pin!(bound);
        let mut chunk = [0_u8; OUTPUT_CHUNK];
        let mut error_line = Vec::new();
        // The last line Claude Code wrote to its error stream with any text, the reason a failed
        // flow gives; the broker scrubs it before it leaves.
        let mut last_error: Option<ErrorReason> = None;
        let (mut is_output_open, mut is_errors_open, mut is_input_open) = (true, true, true);
        let mut asked_end: Option<ProviderSignInEnd> = None;
        // One cancel waits for exit. Repeat callers can ask the broker for settlement.
        let mut cancel = None;
        let mut writing: Option<BoxFuture<'static, Input>> = None;
        let status = loop {
            // An opening failure can already have asked the child to stop. The guest
            // bounds its own stop and reap. A native kill arms one final exit wait.
            let killed = self.ending.asked() == Some(ChildEnd::Kill);
            let event = tokio::select! {
                status = self.child.wait() => FlowEvent::Exited(status),
                input = async { writing.as_mut().expect("a code is being written").await },
                    if writing.is_some() => FlowEvent::Written(input),
                read = self.output.read(&mut chunk), if is_output_open => FlowEvent::Output(read),
                read = self.errors.read_until(b'\n', &mut error_line), if is_errors_open => {
                    FlowEvent::ErrorLine(read)
                }
                input = self.inputs.recv(), if is_input_open => FlowEvent::Input(input),
                () = &mut bound, if asked_end.is_none() || killed => FlowEvent::Bound,
                () = self.end.closed(), if asked_end.is_none() => FlowEvent::Abandoned,
                () = self.ending.kill_due() => FlowEvent::KillDue,
            };
            // The end a stop asks for.
            let stop = match event {
                FlowEvent::Exited(status) => break status,
                FlowEvent::Output(Ok(read)) if read > 0 => {
                    self.scan.pending.extend_from_slice(&chunk[..read]);
                    self.report_prompts();
                    None
                }
                FlowEvent::Output(_) => {
                    is_output_open = false;
                    None
                }
                FlowEvent::ErrorLine(Ok(read)) if read > 0 => {
                    // Never logged, since it may echo what the person pasted; only the last line
                    // with text is kept, as a failed flow's reason.
                    if error_line.starts_with(REFUSED_CODE_START) {
                        self.report_prompt();
                    }
                    keep_error_line(&error_line, &mut last_error);
                    error_line.clear();
                    self.errors.set_limit(ERROR_LINE_CAP);
                    None
                }
                FlowEvent::ErrorLine(_) => {
                    is_errors_open = false;
                    None
                }
                FlowEvent::Input(Some(FlowInput::Code(code, answer))) => {
                    if let Some(input) = self.input.take() {
                        writing = Some(write_code(input, code, answer).boxed());
                    } else {
                        let _unheard = answer.send(Err(io::ErrorKind::WouldBlock.into()));
                    }
                    None
                }
                FlowEvent::Written(input) => {
                    writing = None;
                    self.input = Some(input);
                    None
                }
                FlowEvent::Input(Some(FlowInput::Cancel(answer))) => {
                    if asked_end.is_some() {
                        answer_cancel(answer, Ok(SignInAttemptCancelStatus::NotFound));
                        None
                    } else {
                        cancel = Some(answer);
                        Some(ProviderSignInEnd::Canceled)
                    }
                }
                FlowEvent::Input(None) => {
                    is_input_open = false;
                    None
                }
                FlowEvent::Bound if killed => break Err(io::ErrorKind::TimedOut.into()),
                FlowEvent::Bound => Some(ProviderSignInEnd::Expired),
                // No one waits for the end: the flow is stopped as a cancel stops it.
                FlowEvent::Abandoned => Some(ProviderSignInEnd::Canceled),
                FlowEvent::KillDue => {
                    if let Err(error) = self.child.ask(&mut self.ending, ChildEnd::Kill) {
                        tracing::debug!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "Claude Code's sign-in could not be killed past its stop's grace"
                        );
                        if let Some(answer) = cancel.take() {
                            answer_cancel(answer, Err(error.kind().into()));
                        }
                        break Err(error);
                    }
                    bound
                        .as_mut()
                        .reset(tokio::time::Instant::now() + STOP_GRACE);
                    None
                }
            };
            if let Some(end) = stop
                && asked_end.is_none()
            {
                if let Err(error) = self.child.ask(&mut self.ending, ChildEnd::Stop) {
                    tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Claude Code's sign-in could not be asked to stop"
                    );
                }
                // Never resume a partially written code after asking the process to stop.
                writing = None;
                drop(self.input.take());
                asked_end = Some(end);
            }
        };
        drop(writing);
        if is_errors_open {
            self.drain_errors(error_line, &mut last_error).await;
        }
        let end = match status {
            Ok(true) => ProviderSignInEnd::Finished,
            Ok(false) => asked_end.unwrap_or(ProviderSignInEnd::Failed { reason: last_error }),
            // No exit receipt. Dropping the sender passes the original command to settlement.
            Err(_) => return,
        };
        let canceled = if end == ProviderSignInEnd::Canceled {
            SignInAttemptCancelStatus::Canceled
        } else {
            SignInAttemptCancelStatus::NotFound
        };
        if let Some(answer) = cancel {
            answer_cancel(answer, Ok(canceled));
        }
        if self.end.send(end).is_err() {
            tracing::debug!("a Claude Code sign-in ended after its handle was dropped");
        }
    }

    // Reads what the error stream still holds once the flow has exited, from `line`'s unfinished
    // text on, for up to `ERROR_DRAIN_WAIT`, keeping its last line with text in `last_error`.
    async fn drain_errors(&mut self, mut line: Vec<u8>, last_error: &mut Option<ErrorReason>) {
        let drained = tokio::time::timeout(ERROR_DRAIN_WAIT, async {
            loop {
                match self.errors.read_until(b'\n', &mut line).await {
                    Ok(read) if read > 0 => {
                        keep_error_line(&line, last_error);
                        line.clear();
                        self.errors.set_limit(ERROR_LINE_CAP);
                    }
                    Ok(_) | Err(_) => break,
                }
            }
        })
        .await;
        if drained.is_err() {
            tracing::debug!("Claude Code's sign-in error output was still open after it exited");
        }
        keep_error_line(&line, last_error);
    }

    fn report_prompts(&mut self) {
        for _ in 0..self.scan.take_prompts() {
            self.report_prompt();
        }
    }

    fn report_prompt(&mut self) {
        if self.prompts.try_send(()).is_err() {
            tracing::debug!("a Claude Code sign-in waited for a code while a wait was unread");
        }
    }
}

// Keeps `line` in `last_error` where it holds text once its terminal controls are left out.
fn keep_error_line(line: &[u8], last_error: &mut Option<ErrorReason>) {
    if let Some(reason) = bound_provider_words(strip_terminal_controls(line).trim()) {
        *last_error = Some(reason);
    }
}

// Hands a cancel `status`; one that stopped waiting is let go.
fn answer_cancel(answer: CancelAnswer, status: io::Result<SignInAttemptCancelStatus>) {
    if answer.send(status).is_err() {
        tracing::debug!("a sign-in's cancel stopped waiting for its answer");
    }
}

// Writes `code` and a line end to the flow's input.
async fn write_code(
    mut input: Input,
    code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    answer: oneshot::Sender<io::Result<()>>,
) -> Input {
    let written = async {
        input.write_all(code.as_str().as_bytes()).await?;
        input.write_all(b"\n").await?;
        input.flush().await
    }
    .await;
    if answer.send(written).is_err() {
        tracing::debug!("a sign-in code's writer stopped waiting for its answer");
    }
    input
}

impl ClaudeSignInInput {
    // Hands `input` to the flow and answers what it answered.
    async fn send<Answer>(
        &self,
        input: impl FnOnce(oneshot::Sender<io::Result<Answer>>) -> FlowInput,
    ) -> Result<io::Result<Answer>, ClaudeSignInError> {
        let (answer, answered) = oneshot::channel();
        self.inputs
            .send(input(answer))
            .await
            .map_err(|_unsent| ClaudeSignInError::Ended)?;
        answered
            .await
            .map_err(|_unanswered| ClaudeSignInError::Ended)
    }
}

impl ProviderSignInInput for ClaudeSignInInput {
    fn write_code(
        &self,
        code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.send(|answer| FlowInput::Code(code, answer))
                .await?
                .map_err(ClaudeSignInError::CodeUnwritten)?;
            Ok(())
        }
        .boxed()
    }

    fn cancel(&self) -> BoxFuture<'_, Result<SignInAttemptCancelStatus, DriverError>> {
        async move {
            match self.send(FlowInput::Cancel).await {
                Ok(answer) => Ok(answer.map_err(ClaudeSignInError::Unended)?),
                Err(ClaudeSignInError::Ended) => Ok(SignInAttemptCancelStatus::NotFound),
                Err(error) => Err(error.into()),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests;
