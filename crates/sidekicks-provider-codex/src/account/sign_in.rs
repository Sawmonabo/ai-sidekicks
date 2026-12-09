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
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, PROVIDER_SIGN_IN_USER_CODE_MAX_LEN,
    PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN, ProviderSignInArm, ProviderSignInCancelStatus,
};
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::driver::contract::account::{
    ProviderSignInEnd, ProviderSignInHandle, ProviderSignInInput, ProviderSignInObservation,
    read_sign_in_address,
};
use sidekicks_provider::driver::contract::error::{DriverError, bound_provider_words};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::account::login::CodexLoginAccountParams;
use crate::account::{CodexAccountLegs, account_service_home};
use crate::app_server_protocol::{
    ACCOUNT_LOGIN_CANCEL_METHOD, ACCOUNT_LOGIN_COMPLETED_METHOD, ACCOUNT_LOGIN_START_METHOD,
    CancelLoginAccountParams,
};
use crate::auth_status::{
    CODEX_AUTH_PROBE_TIMEOUT, CodexAccountReading, read_codex_account, read_codex_auth_mode,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::login_notices::{LoginNotice, LoginNotices};

/// What Codex writes into a browser start's refusal when its callback port, and the fallback port
/// beside it, are both held, as by the person's own `codex login` in a terminal.
const CALLBACK_PORT_IN_USE: &str = "is already in use";

/// The cancel's status for a login Codex no longer runs, as one that already ended.
const LOGIN_NOT_FOUND_STATUS: &str = "notFound";

/// The host both arms' addresses are served from.
const CODEX_SIGN_IN_HOST: &str = "auth.openai.com";

/// How long Codex waits for the browser arm's callback before failing the login itself.
const BROWSER_CEILING: Duration = Duration::from_mins(10);

/// How long Codex waits for the device-code arm's code before failing the login itself.
const DEVICE_CODE_CEILING: Duration = Duration::from_mins(15);

/// How long past an arm's ceiling the sign-in waits for Codex's own end before canceling it.
const BOUND_MARGIN: Duration = Duration::from_secs(60);

/// The cancels held for the login, each answered before the next.
const INPUT_CAPACITY: usize = 4;

/// Why Codex's sign-in could not start, take its input or be read after.
#[derive(Debug, thiserror::Error)]
enum CodexAccountSignInError {
    /// Codex answered the start in a shape this build cannot read.
    #[error("Codex answered the sign-in's start in a shape that could not be read")]
    ReplyUnreadable,
    /// Codex answered an address not on its own sign-in host.
    #[error("Codex answered a sign-in address on a host it does not sign in at")]
    AddressRefused,
    /// Codex answered a device code that is not one line of text.
    #[error("Codex answered a device code that could not be read")]
    UserCodeUnreadable,
    /// The sign-in takes no pasted code: its page finishes it with Codex itself.
    #[error("Codex's sign-in takes no pasted code")]
    TakesNoCode,
    /// The sign-in has ended and takes no more input.
    #[error("Codex's sign-in has ended")]
    Ended,
    /// Codex's account read answered in a shape this build cannot read.
    #[error("Codex's account read answered in a shape that could not be read")]
    StatusUnreadable,
    /// No sign-in of the account finished since its last status was observed.
    #[error("no finished Codex sign-in of this account was read")]
    NoFinishedSignIn,
}

/// The status read each account's last finished sign-in took on its own connection, kept until
/// the broker observes it, a later finished sign-in's replacing it.
pub(super) type FinishedSignInReads =
    Mutex<HashMap<ProviderAccountId, Result<ProviderSignInObservation, DriverError>>>;

// The members of the start's reply the sign-in reads, by its arm.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum LoginStartReply {
    #[serde(rename = "chatgpt", rename_all = "camelCase")]
    Chatgpt { login_id: String, auth_url: String },
    #[serde(rename = "chatgptDeviceCode", rename_all = "camelCase")]
    ChatgptDeviceCode {
        login_id: String,
        verification_url: String,
        user_code: String,
    },
}

// The member of a cancel's reply the sign-in reads.
#[derive(Deserialize)]
struct CancelReply {
    #[serde(default)]
    status: Option<String>,
}

// The members of a completion notice the sign-in reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompleted {
    #[serde(default)]
    login_id: Option<String>,
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

// The input of one running login, handed to its task.
struct CodexSignInInput {
    inputs: mpsc::Sender<CancelInput>,
}

// A cancel of a running login, answered on its own channel.
struct CancelInput(oneshot::Sender<Result<ProviderSignInCancelStatus, CodexError>>);

// A started login, run to its end on its own task.
struct Login {
    connection: Arc<CodexAppServerConnection>,
    id: String,
    started_at: Instant,
    notices: mpsc::Receiver<LoginNotice>,
    inputs: mpsc::Receiver<CancelInput>,
    end: oneshot::Sender<ProviderSignInEnd>,
    held: HeldServiceOnHome,
    arm: ProviderSignInArm,
    finish: LoginFinish,
}

// Where a login that finished keeps its status read, and the registry it asks the home's lasting
// service of to restart.
struct LoginFinish {
    provider_account_id: ProviderAccountId,
    registry: Arc<CodexServiceRegistry>,
    finished_sign_ins: Arc<FinishedSignInReads>,
}

// What a started login shows the person: its address, its device code and its bound.
struct ShownLogin {
    verification_uri: HttpsAddress<PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN>,
    user_code: Option<FreeFormText<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>>,
    expires_at: Option<WireInstant>,
}

/// Starts Codex's own sign-in for `provider_account_id`'s `home` on a service held there until
/// the sign-in ends: the home's lasting one while it serves, else the transient one every act on
/// the home shares; on `arm`: the browser arm, which the broker keeps to one per machine, or the
/// device-code arm. Fails with the driver's error where the service cannot start or Codex refuses
/// the start or answers an address off its own sign-in host, the login then canceled.
pub(super) async fn start_codex_sign_in(
    legs: &CodexAccountLegs,
    provider_account_id: ProviderAccountId,
    home: CredentialHome,
    arm: ProviderSignInArm,
) -> Result<ProviderSignInHandle, DriverError> {
    let held = legs
        .registry
        .hold_service_on_home(account_service_home(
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
    let started_at = Instant::now();
    let started = start_login(&connection, arm).await;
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
        started_at,
        notices: received,
        inputs: received_inputs,
        end,
        held,
        arm,
        finish: LoginFinish {
            provider_account_id,
            registry: Arc::clone(&legs.registry),
            finished_sign_ins: Arc::clone(&legs.finished_sign_ins),
        },
    };
    tokio::spawn(login.run());
    Ok(ProviderSignInHandle {
        verification_uri: shown.verification_uri,
        user_code: shown.user_code,
        expires_at: shown.expires_at,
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

/// Who signed in on `provider_account_id`'s home, as the sign-in that finished there last read it
/// through `account/read` on its own connection before it let the home's service go: a `ChatGPT`
/// sign-in is a subscription, named where Codex names its email or, with none, its plan, an API
/// key is one, a Bedrock sign-in comes from elsewhere, and none is signed out. Taken, so a second
/// observe reads none. Fails as that read failed, where its reply could not be read, and where no
/// sign-in of the account finished since the last observe.
pub(super) fn observe_codex_sign_in(
    legs: &CodexAccountLegs,
    provider_account_id: &ProviderAccountId,
) -> Result<ProviderSignInObservation, DriverError> {
    lock(&legs.finished_sign_ins)
        .remove(provider_account_id)
        .unwrap_or_else(|| Err(CodexAccountSignInError::NoFinishedSignIn.into()))
}

/// How the service on `connection` signs in, through `account/read`: its mode, with whether Codex
/// names who signed in, by its email or, with none, its plan, or `None` signed out. Fails as the
/// request does, and where the reply cannot be read, which says nothing of the sign-in.
pub(super) async fn read_signed_in_mode(
    connection: &CodexAppServerConnection,
) -> Result<Option<(ProviderAuthMode, bool)>, DriverError> {
    match read_codex_account(connection, CODEX_AUTH_PROBE_TIMEOUT).await? {
        CodexAccountReading::SignedIn { kind, email, plan } => Ok(Some((
            read_codex_auth_mode(&kind),
            email.is_some() || plan.is_some(),
        ))),
        CodexAccountReading::SignedOut => Ok(None),
        CodexAccountReading::Unreadable => Err(CodexAccountSignInError::StatusUnreadable.into()),
    }
}

impl Login {
    // Waits for Codex's completion of this login, a cancel, the bound or the handle's drop; a
    // finished login reads who signed in on its connection and keeps it. Then closes the
    // connection and lets the service go, a transient one stopped once no other act holds it,
    // before answering the end, so the callback port of the one browser sign-in the broker keeps
    // per machine is free once the broker hears it and a sign-out or removal that follows a
    // failed one finds no process of it in the home.
    async fn run(mut self) {
        let ceiling = login_ceiling(self.arm);
        let bound = tokio::time::sleep(ceiling + BOUND_MARGIN);
        tokio::pin!(bound);
        let mut is_input_open = true;
        let end = loop {
            // Codex's completion first, so a cancel racing it never reads a finished login as
            // canceled.
            tokio::select! {
                biased;
                notice = self.notices.recv() => match notice {
                    Some(LoginNotice::Completed(params)) => {
                        let Some(completed) = read_codex_object::<LoginCompleted>(params.get())
                        else {
                            continue;
                        };
                        // A completion naming no login, or another, is not this one's.
                        if completed.login_id.as_deref() != Some(self.id.as_str()) {
                            continue;
                        }
                        break if completed.success {
                            ProviderSignInEnd::Finished
                        } else if self.started_at.elapsed() >= ceiling {
                            ProviderSignInEnd::Expired
                        } else {
                            // Codex's own words for why, which the person reads under the failure.
                            ProviderSignInEnd::Failed {
                                reason: completed.error.as_deref().and_then(bound_provider_words),
                            }
                        };
                    }
                    Some(LoginNotice::Closed(_)) | None => {
                        break ProviderSignInEnd::Failed { reason: None };
                    }
                },
                input = self.inputs.recv(), if is_input_open => match input {
                    Some(CancelInput(answer)) => {
                        let sent = send_cancel(&self.connection, &self.id).await;
                        // A login Codex no longer ran has ended; its completion settles it.
                        let is_canceled = matches!(sent, Ok(true));
                        let status = sent.map(|is_running| {
                            if is_running {
                                ProviderSignInCancelStatus::Canceled
                            } else {
                                ProviderSignInCancelStatus::NotFound
                            }
                        });
                        if answer.send(status).is_err() {
                            tracing::debug!("a Codex sign-in's cancel stopped waiting");
                        }
                        if is_canceled {
                            break ProviderSignInEnd::Canceled;
                        }
                    }
                    None => is_input_open = false,
                },
                () = &mut bound => {
                    self.cancel_unasked().await;
                    break ProviderSignInEnd::Expired;
                }
                // No one waits for the end: the login is canceled as a cancel cancels it.
                () = self.end.closed() => {
                    self.cancel_unasked().await;
                    break ProviderSignInEnd::Canceled;
                }
            }
        };
        let Self {
            connection,
            end: end_sender,
            held,
            finish,
            ..
        } = self;
        if end == ProviderSignInEnd::Finished {
            let observation = read_signed_in_account(&connection).await;
            lock(&finish.finished_sign_ins).insert(finish.provider_account_id, observation);
        }
        close(&connection).await;
        let is_transient = held.is_transient();
        let codex_home = held.service().home().codex_home.clone();
        held.release().await;
        // The home's lasting service started beside the sign-in holds the sign-in it read at its
        // start, and Codex adopts another process's `auth.json` only for the account it holds, so
        // it restarts in place to read the new one.
        if end == ProviderSignInEnd::Finished
            && is_transient
            && let Some(lasting) = finish
                .registry
                .home_service(&codex_home)
                .filter(|lasting| lasting.is_serving())
        {
            lasting
                .dependencies()
                .events
                .restart_in_place_requested(&lasting);
        }
        if end_sender.send(end).is_err() {
            tracing::debug!("a Codex sign-in ended after its handle was dropped");
        }
    }

    // Cancels the login where no one asked for it, logging a cancel that failed.
    async fn cancel_unasked(&self) {
        if let Err(error) = send_cancel(&self.connection, &self.id).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a Codex sign-in could not be canceled"
            );
        }
    }
}

impl ProviderSignInInput for CodexSignInInput {
    fn write_code(
        &self,
        _code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async { Err(CodexAccountSignInError::TakesNoCode.into()) }.boxed()
    }

    fn cancel(&self) -> BoxFuture<'_, Result<ProviderSignInCancelStatus, DriverError>> {
        async move {
            let (answer, answered) = oneshot::channel();
            self.inputs
                .send(CancelInput(answer))
                .await
                .map_err(|_unsent| CodexAccountSignInError::Ended)?;
            Ok(answered
                .await
                .map_err(|_unanswered| CodexAccountSignInError::Ended)??)
        }
        .boxed()
    }
}

impl From<CodexAccountSignInError> for DriverError {
    fn from(error: CodexAccountSignInError) -> Self {
        Self::Internal(Box::new(error))
    }
}

// Reads the account signed in on `connection`.
async fn read_signed_in_account(
    connection: &CodexAppServerConnection,
) -> Result<ProviderSignInObservation, DriverError> {
    let (mode, is_named) = match read_signed_in_mode(connection).await? {
        Some((mode, is_named)) => (Some(mode), is_named),
        None => (None, false),
    };
    Ok(ProviderSignInObservation::read_now(mode, is_named))
}

// Sends the start on `arm` and reads its reply into the login's id and what it shows; a reply on
// another host is canceled.
async fn start_login(
    connection: &CodexAppServerConnection,
    arm: ProviderSignInArm,
) -> Result<(String, ShownLogin), DriverError> {
    let params = match arm {
        ProviderSignInArm::Browser => CodexLoginAccountParams::Chatgpt {},
        ProviderSignInArm::DeviceCode => CodexLoginAccountParams::ChatgptDeviceCode {},
    };
    let reply = connection
        .request(ACCOUNT_LOGIN_START_METHOD, &params)
        .await
        .map_err(read_start_refusal)?;
    let reply = read_codex_object::<LoginStartReply>(reply.get())
        .ok_or(CodexAccountSignInError::ReplyUnreadable)?;
    let (login_id, address, user_code) = match reply {
        LoginStartReply::Chatgpt { login_id, auth_url } => (login_id, auth_url, None),
        LoginStartReply::ChatgptDeviceCode {
            login_id,
            verification_url,
            user_code,
        } => (login_id, verification_url, Some(user_code)),
    };
    match read_shown_login(&address, user_code) {
        Ok(shown) => Ok((login_id, shown)),
        Err(error) => {
            if let Err(cancel) = send_cancel(connection, &login_id).await {
                tracing::warn!(
                    error = &cancel as &(dyn Error + 'static),
                    "a Codex sign-in refused for its address could not be canceled"
                );
            }
            Err(error.into())
        }
    }
}

// Codex's refusal of a start: its callback port held, the machine's one sign-in in use, answers
// as such; any other, such as device code not turned on, answers `provider.unavailable` with
// Codex's words as its failure detail, which the person reads under the failure.
fn read_start_refusal(error: CodexError) -> DriverError {
    if let CodexError::ProviderRequest { message, .. } = &error
        && message.contains(CALLBACK_PORT_IN_USE)
    {
        return DomainError::new(
            "Another sign-in holds this machine's sign-in port",
            RefusalCode::ProviderAccountSignInInFlight,
        )
        .into();
    }
    error
        .refused_as(
            RefusalCode::ProviderUnavailable,
            "Codex refused to start the sign-in",
        )
        .into()
}

// What the start answered, checked: the address on Codex's own host and the code as text.
fn read_shown_login(
    address: &str,
    user_code: Option<String>,
) -> Result<ShownLogin, CodexAccountSignInError> {
    let verification_uri = read_sign_in_address(address, &[CODEX_SIGN_IN_HOST])
        .ok_or(CodexAccountSignInError::AddressRefused)?;
    let user_code = user_code
        .map(FreeFormText::<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>::new)
        .transpose()
        .map_err(|_unreadable| CodexAccountSignInError::UserCodeUnreadable)?;
    // Codex's own device-code wait is the bound; the browser arm publishes none.
    let expires_at = user_code
        .as_ref()
        .and_then(|_device_code| device_code_expiry());
    Ok(ShownLogin {
        verification_uri,
        user_code,
        expires_at,
    })
}

// When the device-code arm started now reaches Codex's own wait.
fn device_code_expiry() -> Option<WireInstant> {
    let ceiling = jiff::SignedDuration::try_from(DEVICE_CODE_CEILING).ok()?;
    WireInstant::from_timestamp(jiff::Timestamp::now().checked_add(ceiling).ok()?)
}

// Cancels login `login_id`, answering whether Codex still ran it; one it no longer runs has ended
// on its own, and its completion says how.
async fn send_cancel(
    connection: &CodexAppServerConnection,
    login_id: &str,
) -> Result<bool, CodexError> {
    let reply = connection
        .request(
            ACCOUNT_LOGIN_CANCEL_METHOD,
            &CancelLoginAccountParams {
                login_id: login_id.to_owned(),
            },
        )
        .await?;
    Ok(read_codex_object::<CancelReply>(reply.get())
        .and_then(|reply| reply.status)
        .is_none_or(|status| status != LOGIN_NOT_FOUND_STATUS))
}

async fn close(connection: &CodexAppServerConnection) {
    if let Err(error) = connection.close().await {
        tracing::debug!(
            error = &error as &(dyn Error + 'static),
            "a Codex sign-in's connection did not close cleanly"
        );
    }
}

// How long Codex waits on `arm` before failing the login itself.
fn login_ceiling(arm: ProviderSignInArm) -> Duration {
    match arm {
        ProviderSignInArm::Browser => BROWSER_CEILING,
        ProviderSignInArm::DeviceCode => DEVICE_CODE_CEILING,
    }
}

#[cfg(test)]
mod tests;
