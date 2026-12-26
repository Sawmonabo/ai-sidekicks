//! Codex's own interactive `ChatGPT` sign-in on one account's home: `account/login/start` sent on a
//! connection of its own to the service of that home, its lasting one or the transient one every
//! act there shares, held from the start to the end, on the arm the broker gives, `chatgpt` for the
//! browser arm and `chatgptDeviceCode` for the device-code arm, run to the completion Codex sends
//! for this login; and the status read that names who signed in, taken on the same connection once
//! it finished and kept for the broker's observe. The broker keeps one browser sign-in per machine,
//! since Codex's callback listens on one port the machine shares.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::label::plan_names_account;
use sidekicks_contracts::provider::account::record::{
    PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, PROVIDER_SIGN_IN_USER_CODE_MAX_LEN,
    PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::sanitize_sign_in_failure_reason;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ObservedAccountIdentity, ProviderSignInEnd, ProviderSignInHandle, ProviderSignInInput,
    ProviderSignInObservation, ProviderSignInStart, read_sign_in_address,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::account::limits::name_account;
use crate::account::login::CodexLoginAccountParams;
use crate::account::{CodexAccountLegs, account_service_home};
use crate::app_server_protocol::{
    ACCOUNT_LOGIN_CANCEL_METHOD, ACCOUNT_LOGIN_COMPLETED_METHOD, ACCOUNT_LOGIN_START_METHOD,
    CancelLoginAccountParams,
};
use crate::auth_status::{
    CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account, read_codex_auth_mode,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::service::supervisor::CodexServiceId;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::login_notices::{LoginNotice, LoginNotices};

/// The cancels held for the login, each answered before the next.
const INPUT_CAPACITY: usize = 4;

/// Why Codex's sign-in could not start, take its input or be read after.
#[derive(Debug, thiserror::Error)]
enum CodexAccountSignInError {
    /// Codex answered the start in a shape this build cannot read.
    #[error("Codex answered the sign-in's start in a shape that could not be read")]
    ReplyUnreadable,
    /// Codex answered a device code that is not one line of text.
    #[error("Codex answered a device code that could not be read")]
    UserCodeUnreadable,
    /// The sign-in takes no pasted code: its page finishes it with Codex itself.
    #[error("Codex's sign-in takes no pasted code")]
    TakesNoCode,
    /// Codex's account read answered in a shape this build cannot read.
    #[error("Codex's account read answered in a shape that could not be read")]
    StatusUnreadable,
    /// No sign-in of the account finished since its last status was observed.
    #[error("no finished Codex sign-in of this account was read")]
    NoFinishedSignIn,
}

/// The status read each account's last finished sign-in took on its own connection, kept until
/// the broker observes it, a later finished sign-in's replacing it.
pub(super) type FinishedSignInReads = Mutex<HashMap<ProviderAccountId, FinishedLogin>>;

/// The result is valid only for the directories used by this flow.
pub(super) struct FinishedLogin {
    folders: ProviderAccountFolders,
    lasting: Option<CodexServiceId>,
    status: Result<ProviderSignInObservation, DriverError>,
}

// Read ownership separately so even a malformed challenge or completion
// can be canceled by its own id.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginIdentity {
    login_id: String,
}

// The members of the start's reply the sign-in reads, by its arm.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum LoginStartReply {
    #[serde(rename = "chatgpt", rename_all = "camelCase")]
    Chatgpt { auth_url: String },
    #[serde(rename = "chatgptDeviceCode", rename_all = "camelCase")]
    ChatgptDeviceCode {
        verification_url: String,
        user_code: String,
    },
}

// Native cancellation has the same two outcomes as a sign-in attempt.
#[derive(Deserialize)]
struct CancelReply {
    status: SignInAttemptCancelStatus,
}

// The members of a completion notice the sign-in reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompleted {
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

// The input of one running login, handed to its task.
struct CodexSignInInput {
    inputs: mpsc::Sender<CancelInput>,
}

// A cancel of a running login, answered on its own channel.
struct CancelInput(oneshot::Sender<Result<SignInAttemptCancelStatus, CodexError>>);

// A started login, run to its end on its own task.
struct Login {
    connection: Arc<CodexAppServerConnection>,
    id: String,
    user_code: Option<FreeFormText<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>>,
    notices: mpsc::Receiver<LoginNotice>,
    inputs: mpsc::Receiver<CancelInput>,
    end: oneshot::Sender<ProviderSignInEnd>,
    held: HeldServiceOnHome,
    finish: LoginFinish,
}

// Where a login that finished keeps its status read, and the registry it asks the home's lasting
// service of to restart.
struct LoginFinish {
    provider_account_id: ProviderAccountId,
    folders: ProviderAccountFolders,
    registry: Arc<CodexServiceRegistry>,
    finished_sign_ins: Arc<FinishedSignInReads>,
}

// What a started login shows the person: its address and its device code.
struct ShownLogin {
    verification_uri: HttpsAddress<PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN>,
    user_code: Option<FreeFormText<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>>,
}

/// Starts Codex's own sign-in for `provider_account_id`'s `home` on a service held there until
/// the sign-in ends: the home's lasting one while it serves, else the transient one every act on
/// the home shares; on `arm`: the browser arm, which the broker keeps to one per machine, or the
/// device-code arm. Fails with the driver's error where the service cannot start or Codex refuses
/// the start or answers what cannot be shown, the login then canceled.
pub(super) async fn start_codex_sign_in(
    legs: &CodexAccountLegs,
    provider_account_id: ProviderAccountId,
    home: CredentialHome,
    arm: ProviderSignInArm,
    start: &mut ProviderSignInStart,
) -> Result<ProviderSignInHandle, DriverError> {
    let folders = credential_home_folders(Some(&DESCRIPTOR), &home);
    folders
        .verify()
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    start.launch()?;
    let held = legs
        .registry
        .hold_credential_service(account_service_home(
            provider_account_id.clone(),
            home.path().to_path_buf(),
        ))
        .await?;
    // Codex sends a sign-in's end on every connection, this detached one among them.
    let (notices, received) = LoginNotices::open(ACCOUNT_LOGIN_COMPLETED_METHOD);
    let connection = match held.service().open_detached_connection(notices).await {
        Ok(connection) => Arc::new(connection),
        Err(error) => {
            held.release().await;
            return Err(error.into());
        }
    };
    let started = match folders.verify().await {
        Ok(()) if start.cancellation.is_cancelled() => Err(DriverError::Internal(
            std::io::Error::from(std::io::ErrorKind::Interrupted).into(),
        )),
        // After sending, retain the request until its reply identifies the login to cancel.
        Ok(()) => start_login(&connection, arm).await,
        Err(error) => Err(DriverError::Internal(Box::new(error))),
    };
    let (login_id, shown) = match started {
        Ok(started) => started,
        Err(error) => {
            close(&connection).await;
            held.release().await;
            return Err(error);
        }
    };
    let (inputs, received_inputs) = mpsc::channel(INPUT_CAPACITY);
    let (end, completion) = oneshot::channel();
    let login = Login {
        connection,
        id: login_id,
        user_code: shown.user_code.clone(),
        notices: received,
        inputs: received_inputs,
        end,
        held,
        finish: LoginFinish {
            provider_account_id,
            folders,
            registry: Arc::clone(&legs.registry),
            finished_sign_ins: Arc::clone(&legs.finished_sign_ins),
        },
    };
    tokio::spawn(login.run());
    Ok(ProviderSignInHandle {
        verification_uri: shown.verification_uri,
        user_code: shown.user_code,
        // Codex's reply names no bound: its own wait ends the login with its completion.
        expires_at: None,
        is_browser_opened_by_provider: false,
        code_prompts: Box::pin(futures::stream::empty()),
        input: Box::new(CodexSignInInput { inputs }),
        completion: async move {
            completion
                .await
                .unwrap_or(ProviderSignInEnd::Failed { reason: None })
        }
        .boxed(),
    })
}

/// Take the status the login read on its own connection before releasing the
/// service. An abandoned attempt discards that result without another status read.
pub(super) async fn finish_codex_sign_in(
    legs: &CodexAccountLegs,
    provider_account_id: ProviderAccountId,
    home: Option<CredentialHome>,
) -> Result<Option<ProviderSignInObservation>, DriverError> {
    let result = lock(&legs.finished_sign_ins)
        .remove(&provider_account_id)
        .ok_or(CodexAccountSignInError::NoFinishedSignIn)?;
    let Some(home) = home else {
        return Ok(None);
    };
    if result.folders != credential_home_folders(Some(&DESCRIPTOR), &home) {
        return Err(CodexAccountSignInError::NoFinishedSignIn.into());
    }
    result
        .folders
        .verify()
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    // Only the broker's verified selection may restart the exact service that
    // overlapped the transient login. A reused path alone conveys no ownership.
    if let Some(id) = result.lasting
        && let Some(lasting) = legs.registry.home_service(home.path())
        && lasting.id() == id
        && lasting.home().provider_account_id() == Some(&provider_account_id)
        && lasting.is_serving()
    {
        lasting
            .dependencies()
            .events
            .restart_in_place_requested(&lasting);
    }
    // The credentials have changed even when the final status request failed.
    result.status.map(Some)
}

/// Reads the sign-in mode and any usable email or plan on this connection.
/// A signed-out account yields `None`. An unreadable reply or failed
/// request leaves the sign-in unknown and returns an error.
pub(super) async fn read_signed_in_mode(
    connection: &CodexAppServerConnection,
) -> Result<Option<(ProviderAuthMode, ObservedAccountIdentity)>, DriverError> {
    let account = read_codex_account(connection, CODEX_ACCOUNT_READ_TIMEOUT).await?;
    match &account {
        CodexAccountReading::SignedIn { kind, .. } => Ok(Some((
            read_codex_auth_mode(kind),
            name_account(None, account),
        ))),
        CodexAccountReading::SignedOut => Ok(None),
        CodexAccountReading::Unreadable => Err(CodexAccountSignInError::StatusUnreadable.into()),
    }
}

impl Login {
    // Waits for Codex's completion of this login, a cancel or the handle's drop; Codex ends a login
    // its own wait outlived with a completion of its own. A finished login reads who signed in on
    // its connection and keeps it. Then closes the connection and answers the end
    // before it lets the service go, so no other act
    // holding the service delays the end; a sign-out or removal that follows holds the home's
    // service itself, whose stop it waits for.
    async fn run(mut self) {
        let end = self.wait_for_end().await;
        let Self {
            connection,
            end: end_sender,
            held,
            finish,
            ..
        } = self;
        // A later cancel should not wait on the account read or socket close.
        drop(self.inputs);
        let is_finished = end == ProviderSignInEnd::Finished;
        if is_finished {
            let status = match finish.folders.verify().await {
                Ok(()) => read_signed_in_account(&connection).await,
                Err(error) => Err(DriverError::Internal(Box::new(error))),
            };
            let lasting = if held.is_transient() {
                finish
                    .registry
                    .home_service(&held.service().home().codex_home)
                    .filter(|service| service.is_serving())
                    .map(|service| service.id())
            } else {
                None
            };
            lock(&finish.finished_sign_ins).insert(
                finish.provider_account_id.clone(),
                FinishedLogin {
                    folders: finish.folders,
                    lasting,
                    status,
                },
            );
        }
        close(&connection).await;
        if end_sender.send(end).is_err() {
            if is_finished {
                lock(&finish.finished_sign_ins).remove(&finish.provider_account_id);
            }
            tracing::debug!("a Codex sign-in ended after its handle was dropped");
        }
        held.release().await;
    }

    // Codex can acknowledge cancellation after credentials have been saved
    // but before the matching completion is sent. Let that completion win
    // during a bounded settlement wait. The provider owns normal expiry.
    async fn wait_for_end(&mut self) -> ProviderSignInEnd {
        let mut is_input_open = true;
        let mut cancel_answer = None;
        let mut deadline = None;
        let mut end = loop {
            tokio::select! {
                biased;
                notice = self.notices.recv() => match notice {
                    Some(LoginNotice::Completed(params)) => {
                        if read_login_id(params.get()).as_ref() != Some(&self.id) {
                            continue;
                        }
                        let Some(completed) = read_codex_object::<LoginCompleted>(params.get())
                        else {
                            if deadline.is_none() {
                                cancel_unfinished_login(&self.connection, &self.id).await;
                            }
                            break ProviderSignInEnd::Failed { reason: None };
                        };
                        break self.completion(completed);
                    }
                    None => {
                        // Overflow lost a notice. Do not leave the callback open.
                        if deadline.is_none() {
                            cancel_unfinished_login(&self.connection, &self.id).await;
                        }
                        break ProviderSignInEnd::Failed { reason: None };
                    }
                    Some(LoginNotice::Closed(_)) => {
                        break ProviderSignInEnd::Failed { reason: None };
                    }
                },
                () = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    }
                }, if deadline.is_some() => break ProviderSignInEnd::Failed { reason: None },
                input = self.inputs.recv(), if is_input_open => match input {
                    Some(CancelInput(answer)) => {
                        match send_cancel(&self.connection, &self.id).await {
                            Ok(SignInAttemptCancelStatus::Canceled) => cancel_answer = Some(answer),
                            Ok(SignInAttemptCancelStatus::NotFound) => {
                                let _unheard = answer.send(Ok(SignInAttemptCancelStatus::NotFound));
                            }
                            Err(error) => {
                                // A refusal leaves the login running and a later Stop may succeed.
                                let _unheard = answer.send(Err(error));
                                continue;
                            }
                        }
                        deadline = Some(Instant::now() + CODEX_ACCOUNT_READ_TIMEOUT);
                        is_input_open = false;
                        self.inputs.close();
                        while let Ok(cancel) = self.inputs.try_recv() {
                            drop(cancel);
                        }
                    }
                    None => is_input_open = false,
                },
                () = self.end.closed(), if deadline.is_none() => {
                    cancel_unfinished_login(&self.connection, &self.id).await;
                    deadline = Some(Instant::now() + CODEX_ACCOUNT_READ_TIMEOUT);
                    is_input_open = false;
                }
            }
        };
        if let Some(answer) = cancel_answer {
            let status = if end == ProviderSignInEnd::Finished {
                SignInAttemptCancelStatus::NotFound
            } else {
                end = ProviderSignInEnd::Canceled;
                SignInAttemptCancelStatus::Canceled
            };
            let _unheard = answer.send(Ok(status));
        }
        end
    }

    fn completion(&self, completed: LoginCompleted) -> ProviderSignInEnd {
        if completed.success {
            return ProviderSignInEnd::Finished;
        }
        let reason = completed.error.and_then(|message| {
            let mut message = message.replace(&self.id, "***");
            if let Some(code) = &self.user_code {
                message = message.replace(code.as_str(), "***");
            }
            bound_provider_words(&sanitize_sign_in_failure_reason(
                &message,
                PROVIDER_SIGN_IN_FAILURE_REASON_MAX_LEN,
            ))
        });
        ProviderSignInEnd::Failed { reason }
    }
}

async fn cancel_unfinished_login(connection: &CodexAppServerConnection, login_id: &str) {
    if let Err(error) = send_cancel(connection, login_id).await {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "an unfinished Codex sign-in could not be canceled"
        );
    }
}

fn read_login_id(message: &str) -> Option<String> {
    read_codex_object::<LoginIdentity>(message)
        .map(|login| login.login_id)
        .filter(|id| !id.trim().is_empty())
}

impl ProviderSignInInput for CodexSignInInput {
    fn write_code(
        &self,
        _code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async { Err(CodexAccountSignInError::TakesNoCode.into()) }.boxed()
    }

    fn cancel(&self) -> BoxFuture<'_, Result<SignInAttemptCancelStatus, DriverError>> {
        async move {
            let (answer, answered) = oneshot::channel();
            if self.inputs.send(CancelInput(answer)).await.is_err() {
                return Ok(SignInAttemptCancelStatus::NotFound);
            }
            match answered.await {
                Ok(result) => result.map_err(DriverError::from),
                Err(_ended) => Ok(SignInAttemptCancelStatus::NotFound),
            }
        }
        .boxed()
    }
}

impl From<CodexAccountSignInError> for DriverError {
    fn from(error: CodexAccountSignInError) -> Self {
        match error {
            CodexAccountSignInError::ReplyUnreadable
            | CodexAccountSignInError::UserCodeUnreadable => provider_failure_refusal(
                &DESCRIPTOR.provider_id(),
                "Codex did not provide a usable sign-in address or code",
                RefusalCode::ProviderAccountSignInUnsupported,
                None,
                error,
            )
            .into(),
            _ => Self::Internal(Box::new(error)),
        }
    }
}

// Reads the account signed in on `connection`.
async fn read_signed_in_account(
    connection: &CodexAppServerConnection,
) -> Result<ProviderSignInObservation, DriverError> {
    let Some((mode, identity)) = read_signed_in_mode(connection).await? else {
        return Ok(ProviderSignInObservation::read_now(None, false));
    };
    let is_named = identity.email.is_some()
        || identity
            .plan
            .as_ref()
            .is_some_and(|plan| plan_names_account(plan.as_str()));
    let mut observation = ProviderSignInObservation::read_now(Some(mode), is_named);
    observation.identity = identity;
    Ok(observation)
}

// Sends the start on `arm` and reads its reply into the login's id and what it shows; a reply
// that cannot be shown is canceled.
async fn start_login(
    connection: &CodexAppServerConnection,
    arm: ProviderSignInArm,
) -> Result<(String, ShownLogin), DriverError> {
    let params = match arm {
        ProviderSignInArm::Browser => CodexLoginAccountParams::Chatgpt {},
        ProviderSignInArm::DeviceCode => CodexLoginAccountParams::ChatgptDeviceCode {},
    };
    let reply = connection
        .request_within(
            ACCOUNT_LOGIN_START_METHOD,
            &params,
            CODEX_ACCOUNT_READ_TIMEOUT,
        )
        .await
        .map_err(read_start_refusal)?;
    let login_id = read_login_id(reply.get()).ok_or(CodexAccountSignInError::ReplyUnreadable)?;
    let challenge = read_codex_object::<LoginStartReply>(reply.get());
    let shown = match (arm, challenge) {
        (ProviderSignInArm::Browser, Some(LoginStartReply::Chatgpt { auth_url })) => {
            read_shown_login(&auth_url, None)
        }
        (
            ProviderSignInArm::DeviceCode,
            Some(LoginStartReply::ChatgptDeviceCode {
                verification_url,
                user_code,
            }),
        ) => read_shown_login(&verification_url, Some(user_code)),
        _ => Err(CodexAccountSignInError::ReplyUnreadable),
    };
    match shown {
        Ok(shown) => Ok((login_id, shown)),
        Err(error) => {
            cancel_unfinished_login(connection, &login_id).await;
            Err(error.into())
        }
    }
}

// The transport has already removed any verification material.
fn read_start_refusal(error: CodexError) -> DriverError {
    error
        .refused_as(
            RefusalCode::ProviderUnavailable,
            "Codex refused to start the sign-in",
        )
        .into()
}

// The daemon removes issuer overrides before starting a managed login. Only
// Codex's default issuer may open a browser on the person's machine.
fn read_shown_login(
    address: &str,
    user_code: Option<String>,
) -> Result<ShownLogin, CodexAccountSignInError> {
    let verification_uri = read_sign_in_address(address, &["auth.openai.com"])
        .ok_or(CodexAccountSignInError::ReplyUnreadable)?;
    if user_code
        .as_ref()
        .is_some_and(|code| code.trim().is_empty())
    {
        return Err(CodexAccountSignInError::UserCodeUnreadable);
    }
    let user_code = user_code
        .map(FreeFormText::<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>::new)
        .transpose()
        .map_err(|_unreadable| CodexAccountSignInError::UserCodeUnreadable)?;
    Ok(ShownLogin {
        verification_uri,
        user_code,
    })
}

// Cancels login `login_id`, answering whether Codex still ran it; one it no longer runs has ended
// on its own, and its completion says how.
async fn send_cancel(
    connection: &CodexAppServerConnection,
    login_id: &str,
) -> Result<SignInAttemptCancelStatus, CodexError> {
    let reply = connection
        .request_within(
            ACCOUNT_LOGIN_CANCEL_METHOD,
            &CancelLoginAccountParams {
                login_id: login_id.to_owned(),
            },
            CODEX_ACCOUNT_READ_TIMEOUT,
        )
        .await?;
    read_codex_object::<CancelReply>(reply.get())
        .map(|reply| reply.status)
        .ok_or_else(|| CodexError::Unanswered {
            method: ACCOUNT_LOGIN_CANCEL_METHOD.to_owned(),
            cause: CodexUnansweredCause::InvalidReply,
        })
}

async fn close(connection: &CodexAppServerConnection) {
    if let Err(error) = connection.close().await {
        tracing::debug!(
            error = &error as &(dyn Error + 'static),
            "a Codex sign-in's connection did not close cleanly"
        );
    }
}

#[cfg(test)]
mod tests;
