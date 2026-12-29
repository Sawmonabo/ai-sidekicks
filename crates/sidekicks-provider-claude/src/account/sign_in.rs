//! Claude Code owns the login and callback on an isolated account home. The initiating client
//! opens the provider's automatic address locally, or shows the provider's manual address for
//! another device. Both paths require an explicit completion reply and a checked account read.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::channel::mpsc as prompt_channel;
use futures::future::{BoxFuture, FusedFuture as _};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::sanitize_sign_in_failure_reason;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderSignInEnd, ProviderSignInHandle, ProviderSignInInput, ProviderSignInObservation,
    ProviderSignInStart, read_sign_in_address,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::terminal_text::strip_terminal_controls;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Take};
use tokio::sync::{mpsc, oneshot};

use crate::DESCRIPTOR;
use crate::account::credentials::CUSTOM_SIGN_IN_HOST_VARIABLE;
use crate::account::discovery::{Subscription, read_subscription};
use crate::account::sign_in::process::{Input, Output, SignInChild, SignInProcess, settle_login};
use crate::account::{ClaudeAccountCommand, ClaudeAccountLegs, CompletedLogin, SIGN_IN_FOLDER};
use crate::session::process::{CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeLaunchToken};
use crate::session::transport::sign_in::{SignInOperation, SignInReply, SignInRequest};
use crate::spawn::launch::control_only::{
    CLAUDE_SUBSCRIPTION_SOURCE, ClaudeSignInSources, probe_claude_sign_in,
};
use crate::spawn::one_shot_command::{
    ClaudeCommandInput, compose_claude_subcommand_arguments, compose_claude_subcommand_settings,
};

mod process;

/// Bound the status command before falling back to the process that fetches the profile.
const STATUS_WAIT: Duration = Duration::from_secs(10);

/// Exact hosts used by Claude Code for subscription sign-in.
const CLAUDE_SIGN_IN_HOSTS: [&str; 2] = ["claude.ai", "claude.com"];

/// How long the flow has to write its address before it is stopped.
const ADDRESS_WAIT: Duration = Duration::from_secs(30);

/// How long a sign-in may run before it is stopped as expired; Claude Code names no bound.
const SIGN_IN_BOUND: Duration = Duration::from_mins(15);

/// How long a flow asked to stop has before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The most of one error output line held, far above the refusal line's length; a longer line is
/// read in pieces of this length.
const ERROR_LINE_CAP: u64 = 4 * 1024;

/// Allow the last buffered reply or failure line to arrive after the process exits.
const PIPE_DRAIN_WAIT: Duration = Duration::from_secs(1);

/// One stream frame, including its line ending. Use the same ceiling as the session reader.
const CONTROL_LINE_CAP: u64 = CLAUDE_OUTPUT_LINE_MAX_BYTES as u64 + 1;

/// The code prompts held for the broker, which reads each at once; a fuller queue already says
/// the flow waits.
const PROMPT_CAPACITY: usize = 4;

/// The inputs held for the flow, a code or a cancel, each answered before the next.
const INPUT_CAPACITY: usize = 4;

/// A failed flow's reason, the last line with text Claude Code wrote to its error stream.
type ErrorReason = FreeFormText<PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN>;

// One input to a running flow, each answered on its own channel.
enum FlowInput {
    Callback(Vec<u8>, oneshot::Sender<io::Result<()>>),
    Cancel(CancelAnswer),
}

// Where a cancel's answer goes.
type CancelAnswer = oneshot::Sender<io::Result<SignInAttemptCancelStatus>>;

// A started flow, run to its end on its own task.
struct Flow {
    child: SignInChild,
    input: Option<Input>,
    output: Take<BufReader<Output>>,
    errors: Take<BufReader<Output>>,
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
/// arrives in time. The initiating client alone opens the page.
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
    let (_, working_folder) = legs
        .sources
        .command_folders(executable, &folders)
        .await
        .map_err(ClaudeSignInError::WorkingFolder)?;
    // Login has a freshly created configuration folder. Only the credential store is reused.
    let settings = compose_claude_subcommand_settings(executable, Some(Vec::new()));
    let mut arguments = compose_claude_subcommand_arguments(&settings, &[]);
    arguments.extend(
        legs.launcher
            .compose_isolated_read_arguments(executable, None)
            .await?,
    );
    command.verify(&legs.sources, &folders).await?;
    let SignInProcess {
        child,
        input,
        output,
        errors,
    } = match SignInProcess::start(
        &legs.sources.0,
        executable,
        arguments,
        &working_folder,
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
        output: BufReader::new(output).take(CONTROL_LINE_CAP),
        errors: BufReader::new(errors).take(ERROR_LINE_CAP),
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
        result = flow.open(arm) => result.and_then(|(address, method)| {
            read_sign_in_address(&address, &hosts)
                .map(|uri| (uri, method))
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
    let (verification_uri, method) = match address {
        Ok(address) => address,
        Err(error) => {
            // The process still owns its account home until its actual exit is confirmed.
            flow.stop(ProviderSignInEnd::Failed { reason: None }, None)
                .await;
            if let Err(command) = completion.await {
                start.settle_before_release(settle_login(command).boxed());
            }
            return Err(error);
        }
    };
    tokio::spawn(flow.run(method));
    Ok(ProviderSignInHandle {
        verification_uri,
        user_code: None,
        expires_at: None,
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
    let status = checked_status(legs, command, &folders).await?;
    let is_authenticated = status.is_some();
    let mut estimate = None;
    if let Some(status) = status {
        estimate = status.expires_at;
        if status.identity.email.is_some() {
            let mut observation = ProviderSignInObservation::read_now(
                Some(ProviderAuthMode::OauthSubscription),
                true,
            );
            observation.identity = status.identity;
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
        // Initialize can populate the profile. Take the email and organization together
        // from one fresh reply, never combining an old workspace with a new address.
        if observation.identity.email.is_some()
            && let Some(status) = checked_status(legs, command, &folders).await?
            && status.identity.email == observation.identity.email
        {
            observation.identity = status.identity;
            estimate = status.expires_at.or(estimate);
        }
        observation.sign_in_needed_at_estimate = estimate;
    }
    Ok(observation)
}

async fn checked_status(
    legs: &ClaudeAccountLegs,
    command: &ClaudeAccountCommand,
    folders: &ProviderAccountFolders,
) -> Result<Option<Subscription>, DriverError> {
    command.verify(&legs.sources, folders).await?;
    let status = tokio::time::timeout(STATUS_WAIT, read_login_status(legs, command, folders))
        .await
        .ok()
        .flatten();
    command.verify(&legs.sources, folders).await?;
    Ok(status)
}

// Ask for the login's end, never the short-lived access token's expiry. Keep command output
// out of diagnostics because it includes the person's profile.
async fn read_login_status(
    legs: &ClaudeAccountLegs,
    command: &ClaudeAccountCommand,
    folders: &ProviderAccountFolders,
) -> Option<Subscription> {
    let executable = &command.executable;
    let (account_home, working_folder) = legs
        .sources
        .command_folders(executable, folders)
        .await
        .ok()?;
    command.verify(&legs.sources, folders).await.ok()?;
    read_subscription(
        &legs.sources.0.spawner,
        executable,
        Some(&account_home),
        &working_folder,
        ClaudeCommandInput::LoginStatus(command.selection(folders).ok()?),
    )
    .await
    .ok()
    .flatten()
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

// Only the sign-in controls use these private pipes. A raw provider message recorder must never
// see an authorization address, a pasted code or a profile returned on successful completion.
async fn write_frame(input: &mut Input, frame: Vec<u8>) -> io::Result<()> {
    input.write_all(&frame).await?;
    input.flush().await
}

// A stream can carry unrelated frames. EOF, a truncated frame and a successful process exit
// are all distinct from Claude Code confirming the matching request.
async fn read_reply(
    output: &mut Take<BufReader<Output>>,
    operation: SignInOperation,
) -> io::Result<SignInReply> {
    let mut line = Vec::new();
    loop {
        output.set_limit(CONTROL_LINE_CAP);
        if output.read_until(b'\n', &mut line).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line.pop() != Some(b'\n') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(reply) = operation.read_reply(&line)? {
            return Ok(reply);
        }
        line.clear();
    }
}

// Wait for an exit receipt even if the reply arrives first. After exit only bytes already
// in transit can establish the outcome. A plain EOF on a stopped browser wait is expected,
// but losing the result of a manual callback leaves a possible credential write.
async fn drain_completion(
    stop: impl Future<Output = io::Result<()>>,
    reply: impl Future<Output = io::Result<SignInReply>>,
    method: ProviderSignInArm,
    interrupted: ProviderSignInEnd,
) -> (io::Result<()>, ProviderSignInEnd) {
    tokio::pin!(stop, reply);
    let (status, answer) = tokio::select! {
        result = &mut reply => (stop.await, Some(result)),
        status = &mut stop => (status, tokio::time::timeout(PIPE_DRAIN_WAIT, reply).await.ok()),
    };
    let outcome = match answer {
        Some(Ok(SignInReply::Completed)) => ProviderSignInEnd::Finished,
        Some(Ok(_)) => ProviderSignInEnd::Failed { reason: None },
        Some(Err(error))
            if method == ProviderSignInArm::Browser
                && error.kind() == io::ErrorKind::UnexpectedEof =>
        {
            interrupted
        }
        Some(Err(_)) | None => ProviderSignInEnd::Unconfirmed { stopped: true },
    };
    (status, outcome)
}

impl Flow {
    // Drain stderr alongside stdout so a provider refusal can never block the address.
    async fn open(
        &mut self,
        arm: ProviderSignInArm,
    ) -> Result<(String, ProviderSignInArm), DriverError> {
        let input = self
            .input
            .as_mut()
            .expect("the new sign-in still owns its input");
        write_frame(
            input,
            SignInRequest::Authenticate {
                login_with_claude_ai: true,
            }
            .encode(),
        )
        .await
        .map_err(ClaudeSignInError::Start)?;
        let mut last_error = None;
        let mut line = Vec::new();
        let mut errors_open = true;
        let reply = {
            let response = read_reply(&mut self.output, SignInOperation::Authenticate);
            tokio::pin!(response);
            loop {
                tokio::select! {
                    result = &mut response => break result,
                    result = self.errors.read_until(b'\n', &mut line), if errors_open => {
                        errors_open = result.map_err(ClaudeSignInError::Output)? != 0;
                        keep_error_line(&line, &mut last_error);
                        line.clear();
                        self.errors.set_limit(ERROR_LINE_CAP);
                    }
                }
            }
        };
        match reply {
            Ok(SignInReply::Addresses {
                automatic_url,
                manual_url,
            }) => {
                if arm == ProviderSignInArm::Browser
                    && let Some(address) = automatic_url
                {
                    write_frame(input, SignInRequest::Wait.encode())
                        .await
                        .map_err(ClaudeSignInError::Start)?;
                    return Ok((address, ProviderSignInArm::Browser));
                }
                return Ok((manual_url, ProviderSignInArm::DeviceCode));
            }
            Ok(SignInReply::Refused(Some(reason))) => {
                keep_error_line(reason.as_bytes(), &mut last_error);
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof && errors_open => {
                self.drain_errors(line, &mut last_error).await;
            }
            Ok(SignInReply::Refused(None) | SignInReply::Completed) | Err(_) => {}
        }
        Err(sign_in_unavailable(
            ClaudeSignInError::NoAddress,
            last_error,
        ))
    }

    // Claude's loopback listener completes the browser arm without asking for a pasted code.
    // The manual arm completes on its callback reply. A refusal consumes the provider's flow.
    async fn run(mut self, method: ProviderSignInArm) {
        let mut awaiting_code = method == ProviderSignInArm::DeviceCode;
        if awaiting_code {
            self.report_prompt();
        }
        let operation = if awaiting_code {
            SignInOperation::Callback
        } else {
            SignInOperation::Wait
        };
        let mut cancel = None;
        let mut exited = None;
        let outcome = {
            let reply = read_reply(&mut self.output, operation).fuse();
            let mut sink = tokio::io::sink();
            let discard = tokio::io::copy(self.errors.get_mut(), &mut sink);
            let bound = tokio::time::sleep(SIGN_IN_BOUND);
            tokio::pin!(reply, discard, bound);
            let mut draining = true;
            let mut receiving = true;
            let mut writing: Option<BoxFuture<'static, Option<Input>>> = None;
            let end = loop {
                tokio::select! {
                    biased;
                    result = async { writing.as_mut().expect("a callback is being written").await },
                        if writing.is_some() => {
                        writing = None;
                        let Some(input) = result else {
                            // A failed flush can follow a complete callback write.
                            break ProviderSignInEnd::Unconfirmed { stopped: true };
                        };
                        self.input = Some(input);
                    }
                    result = &mut reply, if writing.is_none() => {
                        break match result {
                            Ok(SignInReply::Completed) if !awaiting_code => {
                                ProviderSignInEnd::Finished
                            }
                            // Once the provider can exchange a code, a lost reply can mask a
                            // credential change. Only finish() can confirm that its writer stopped.
                            Err(_) if !awaiting_code => {
                                ProviderSignInEnd::Unconfirmed { stopped: true }
                            }
                            Ok(_) | Err(_) => ProviderSignInEnd::Failed { reason: None },
                        };
                    }
                    status = self.child.wait() => {
                        // Nothing can cancel an exited process. Resolve the buffered reply first.
                        exited = Some(status);
                        break if awaiting_code {
                            ProviderSignInEnd::Failed { reason: None }
                        } else {
                            ProviderSignInEnd::Unconfirmed { stopped: true }
                        };
                    }
                    () = &mut bound => break ProviderSignInEnd::Expired,
                    () = self.end.closed() => break ProviderSignInEnd::Canceled,
                    input = self.inputs.recv(), if receiving => match input {
                        Some(FlowInput::Cancel(answer)) => {
                            cancel = Some(answer);
                            break ProviderSignInEnd::Canceled;
                        }
                        Some(FlowInput::Callback(frame, answer)) => {
                            if !awaiting_code {
                                let _unheard = answer.send(Err(io::ErrorKind::WouldBlock.into()));
                                continue;
                            }
                            awaiting_code = false;
                            let input = self.input.take().expect("only one callback can be sent");
                            writing = Some(write_callback(input, frame, answer).boxed());
                        }
                        None => receiving = false,
                    },
                    _ = &mut discard, if draining => draining = false,
                }
            };
            if awaiting_code || reply.is_terminated() {
                end
            } else {
                // Keep the same read, including any partial frame. A successful exchange can
                // race a cancel, an exit, or a failure writing the end of a callback.
                drop(writing);
                drop(self.input.take());
                let prior_exit = exited.take();
                let stop = async {
                    match prior_exit {
                        Some(status) => status,
                        None => self.child.stop(false).await,
                    }
                };
                let settle = drain_completion(stop, reply, method, end);
                tokio::pin!(settle);
                let (status, outcome) = tokio::select! {
                    result = &mut settle => result,
                    _ = &mut discard, if draining => settle.await,
                };
                exited = Some(status);
                outcome
            }
        };
        if let Some(status) = exited {
            self.finish(status, outcome, cancel);
        } else {
            self.stop(outcome, cancel).await;
        }
    }

    async fn stop(mut self, outcome: ProviderSignInEnd, cancel: Option<CancelAnswer>) {
        drop(self.input.take());
        let mut stdout = tokio::io::sink();
        let mut stderr = tokio::io::sink();
        let drain = async {
            tokio::join!(
                tokio::io::copy(self.output.get_mut(), &mut stdout),
                tokio::io::copy(self.errors.get_mut(), &mut stderr),
            )
        };
        let status = {
            let stop = self.child.stop(outcome == ProviderSignInEnd::Finished);
            tokio::pin!(stop);
            tokio::select! {
                result = &mut stop => result,
                _ = drain => stop.await,
            }
        };
        self.finish(status, outcome, cancel);
    }

    fn finish(
        self,
        status: io::Result<()>,
        outcome: ProviderSignInEnd,
        cancel: Option<CancelAnswer>,
    ) {
        if let Err(error) = status {
            if let Some(answer) = cancel {
                answer_cancel(answer, Err(error.kind().into()));
            }
            // Without an exit receipt, dropping the sender sends the command to settlement.
            return;
        }
        if let Some(answer) = cancel {
            let status = if outcome == ProviderSignInEnd::Canceled {
                SignInAttemptCancelStatus::Canceled
            } else {
                SignInAttemptCancelStatus::NotFound
            };
            answer_cancel(answer, Ok(status));
        }
        let _abandoned = self.end.send(outcome);
    }

    // Reads what the error stream still holds once the flow has exited, from `line`'s unfinished
    // text on, for up to `PIPE_DRAIN_WAIT`, keeping its last line with text in `last_error`.
    async fn drain_errors(&mut self, mut line: Vec<u8>, last_error: &mut Option<ErrorReason>) {
        let drained = tokio::time::timeout(PIPE_DRAIN_WAIT, async {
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

// Claude's manual page gives the two callback fields as one code#state value.
fn callback_parts(text: &str) -> Option<(&str, &str)> {
    let (code, state) = text.trim().split_once('#')?;
    let (code, state) = (code.trim(), state.trim());
    (!code.is_empty() && !state.is_empty()).then_some((code, state))
}

// Keep stdin open after a successful write until Claude Code replies to the callback.
async fn write_callback(
    mut input: Input,
    frame: Vec<u8>,
    answer: oneshot::Sender<io::Result<()>>,
) -> Option<Input> {
    let written = write_frame(&mut input, frame).await;
    let sent = written.is_ok();
    let _unheard = answer.send(written);
    sent.then_some(input)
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
    fn prepare_code(
        &self,
        code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> Option<BoxFuture<'_, Result<(), DriverError>>> {
        let (code, state) = callback_parts(code.as_str())?;
        let frame = SignInRequest::Callback { code, state }.encode();
        Some(
            async move {
                self.send(|answer| FlowInput::Callback(frame, answer))
                    .await?
                    .map_err(ClaudeSignInError::CodeUnwritten)?;
                Ok(())
            }
            .boxed(),
        )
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
