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
use tokio_util::sync::CancellationToken;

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
use crate::service::supervisor::personal_home::LoginCheck;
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
    /// Codex may have saved credentials without a usable challenge and completion.
    #[error("the Codex sign-in could not be verified")]
    UnverifiedLogin,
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

// The hold and the admission check belong to the same service through
// rejection, cancellation and any late callback on the private socket.
struct LoginAttempt {
    held: HeldServiceOnHome,
    connection: Arc<CodexAppServerConnection>,
    check: LoginCheck,
}

// A started login, run to its end on its own task.
struct Login {
    attempt: LoginAttempt,
    id: String,
    user_code: Option<FreeFormText<PROVIDER_SIGN_IN_USER_CODE_MAX_LEN>>,
    notices: mpsc::Receiver<LoginNotice>,
    inputs: mpsc::Receiver<CancelInput>,
    end: oneshot::Sender<ProviderSignInEnd>,
    finish: LoginFinish,
    cancel: CancelState,
}

// Never issue a second cancellation after a request may have reached Codex.
enum CancelState {
    Open,
    Acknowledged,
    Unanswered,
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

// An unidentified start cannot authorize canceling any broadcast login id.
enum Opening {
    Identified {
        id: String,
        shown: Result<ShownLogin, DriverError>,
    },
    Unconfirmed(DriverError),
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
    let selected = account_service_home(provider_account_id.clone(), home.path().to_path_buf());
    let held = legs
        .registry
        .hold_credential_service(selected, &folders)
        .await?;
    // Codex sends a sign-in's end on every connection, this detached one among them.
    let (notices, received) = LoginNotices::open(ACCOUNT_LOGIN_COMPLETED_METHOD);
    let connection = match held.service().open_detached_connection(notices).await {
        Ok(connection) => Arc::new(connection),
        Err(error) => {
            held.release().await?;
            return Err(error.into());
        }
    };
    let check = match held.service().begin_login_check() {
        Ok(check) => check,
        Err(error) => {
            close(&connection).await;
            held.release().await?;
            return Err(error.into());
        }
    };
    let started = match held.verify().await {
        // After sending, retain the request until its reply identifies the login to cancel.
        Ok(()) => {
            // The broker still holds the home and blocks new renewals. An older
            // answer may be waiting to write on another service's connection.
            held.service().signing_in(&provider_account_id);
            if let Some(renewer) = legs.dependencies.switching.token_renewer() {
                renewer.supersede_for_sign_in(&provider_account_id);
            }
            start_login(&connection, arm, &start.cancellation, &held).await
        }
        Err(error) => Err(error.into()),
    };
    let attempt = LoginAttempt {
        held,
        connection,
        check,
    };
    let finish = LoginFinish {
        provider_account_id,
        folders,
        registry: Arc::clone(&legs.registry),
        finished_sign_ins: Arc::clone(&legs.finished_sign_ins),
    };
    // The provider owns normal expiry. Only a lost callback needs a local
    // bound, measured from the original start, never from a later cancel.
    let expires = Instant::now()
        + match arm {
            ProviderSignInArm::Browser => Duration::from_mins(10),
            ProviderSignInArm::DeviceCode => Duration::from_mins(15),
        };
    let (login_id, shown) = match started {
        Ok(Opening::Identified { id, shown }) => (id, shown),
        Ok(Opening::Unconfirmed(error)) => {
            start.settle_before_release(
                settle_callback(attempt, received, None, expires)
                    .map(Ok)
                    .boxed(),
            );
            return Err(error);
        }
        Err(error) => {
            attempt.check.release();
            close(&attempt.connection).await;
            attempt.held.release().await?;
            return Err(error);
        }
    };
    let shown = match attempt
        .held
        .verify()
        .await
        .map_err(DriverError::from)
        .and(shown)
    {
        Ok(shown) => shown,
        Err(error) => {
            finish
                .reject_opening(start, attempt, received, login_id, expires)
                .await;
            return Err(error);
        }
    };
    let (inputs, received_inputs) = mpsc::channel(INPUT_CAPACITY);
    let (end, completion) = oneshot::channel();
    let login = Login {
        attempt,
        id: login_id,
        user_code: shown.user_code.clone(),
        notices: received,
        inputs: received_inputs,
        end,
        finish,
        cancel: CancelState::Open,
    };
    tokio::spawn(login.run(expires));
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
                .unwrap_or(ProviderSignInEnd::Unconfirmed { stopped: false })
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

impl LoginFinish {
    // An unusable challenge can still complete. Keep the admission check until
    // this callback arrives or its original settlement deadline expires.
    async fn reject_opening(
        &self,
        start: &mut ProviderSignInStart,
        attempt: LoginAttempt,
        mut received: mpsc::Receiver<LoginNotice>,
        id: String,
        expires: Instant,
    ) {
        let deadline =
            cancel_unfinished_login(&attempt.held, &attempt.connection, &id, expires).await;
        let completed = tokio::select! {
            biased;
            result = next_completion(&mut received, &id) => result,
            () = start.cancellation.cancelled() => None,
            () = tokio::time::sleep_until(cancel_deadline(deadline)) => None,
        };
        let Some(completed) = completed else {
            start.settle_before_release(
                settle_callback(attempt, received, Some(id), deadline)
                    .map(Ok)
                    .boxed(),
            );
            return;
        };
        attempt.check.confirm(None).await;
        if completed.success {
            self.unverified();
            start.finished_before_opening();
        }
        close(&attempt.connection).await;
    }

    fn answer(&self, answer: oneshot::Sender<ProviderSignInEnd>, end: ProviderSignInEnd) {
        if let Err(unheard) = answer.send(end) {
            if unheard == ProviderSignInEnd::Finished {
                lock(&self.finished_sign_ins).remove(&self.provider_account_id);
            }
            tracing::debug!("a Codex sign-in ended after its handle was dropped");
        }
    }

    // Preserve uncertainty without reading a replacement account or restarting
    // another service before the original callback has settled.
    fn unverified(&self) {
        self.retain(None, Err(CodexAccountSignInError::UnverifiedLogin.into()));
    }

    fn retain(
        &self,
        lasting: Option<CodexServiceId>,
        status: Result<ProviderSignInObservation, DriverError>,
    ) {
        lock(&self.finished_sign_ins).insert(
            self.provider_account_id.clone(),
            FinishedLogin {
                folders: self.folders.clone(),
                lasting,
                status,
            },
        );
    }
}

impl Login {
    async fn run(mut self, mut expires: Instant) {
        let observed = self.wait_for_end(&mut expires).await;
        let Self {
            attempt,
            id,
            notices,
            inputs,
            end: answer,
            finish,
            cancel,
            ..
        } = self;
        drop(inputs);
        let Some(end) = observed else {
            finish.unverified();
            // A detached socket can disappear before its callback. Keep any
            // earlier cancellation deadline and never send a second cancel.
            if matches!(cancel, CancelState::Open) && Instant::now() < expires {
                expires =
                    cancel_unfinished_login(&attempt.held, &attempt.connection, &id, expires).await;
            }
            settle_callback(attempt, notices, Some(id), expires).await;
            finish.answer(answer, ProviderSignInEnd::Finished);
            return;
        };
        let LoginAttempt {
            held,
            connection,
            check,
        } = attempt;
        // Codex can reload its managed policy and then report failure while
        // reading the account. Preserve its verdict and check the new policy.
        check.confirm(None).await;
        if end == ProviderSignInEnd::Finished {
            let status = held.access(|_| read_signed_in_account(&connection)).await;
            let lasting = if held.is_transient() {
                finish
                    .registry
                    .home_service(&held.service().home().codex_home)
                    .filter(|service| service.is_serving())
                    .map(|service| service.id())
            } else {
                None
            };
            finish.retain(lasting, status);
        }
        close(&connection).await;
        // Do not wait for unrelated users of a shared transient before
        // reporting a settled login to the broker.
        finish.answer(answer, end);
        if let Err(error) = held.release().await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the Codex sign-in service could not be retired"
            );
        }
    }

    // An acknowledged cancel can race credentials already saved. A matching
    // negative completion settles the broker's cancellation, but the primary
    // still needs to confirm its policy. A lost verdict remains unavailable.
    async fn wait_for_end(&mut self, deadline: &mut Instant) -> Option<ProviderSignInEnd> {
        let mut is_input_open = true;
        let mut cancel_answer = None;
        let mut end = loop {
            tokio::select! {
                biased;
                notice = next_completion(&mut self.notices, &self.id) => {
                    break notice.map(|completed| self.completion(completed));
                }
                () = tokio::time::sleep_until(*deadline) => break None,
                input = self.inputs.recv(), if is_input_open => match input {
                    Some(CancelInput(answer)) => {
                        let result =
                            send_cancel(&self.attempt.connection, &self.id, *deadline).await;
                        self.cancel = match result {
                            Ok(SignInAttemptCancelStatus::Canceled) => {
                                cancel_answer = Some(answer);
                                CancelState::Acknowledged
                            }
                            Ok(SignInAttemptCancelStatus::NotFound) => {
                                let _unheard = answer.send(Ok(SignInAttemptCancelStatus::NotFound));
                                CancelState::Acknowledged
                            }
                            Err(error @ CodexError::Unanswered { .. }) => {
                                let _unheard = answer.send(Err(error));
                                CancelState::Unanswered
                            }
                            Err(error) => {
                                // A refusal leaves the login running and a later Stop may succeed.
                                let _unheard = answer.send(Err(error));
                                continue;
                            }
                        };
                        // An unanswered cancel can leave the original login running.
                        if matches!(self.cancel, CancelState::Acknowledged) {
                            *deadline = cancel_deadline(*deadline);
                        }
                        is_input_open = false;
                        self.inputs.close();
                        while let Ok(cancel) = self.inputs.try_recv() {
                            drop(cancel);
                        }
                    }
                    None => is_input_open = false,
                },
                () = self.end.closed(), if matches!(self.cancel, CancelState::Open) => break None,
            }
        };
        if let Some(answer) = cancel_answer {
            let status = if matches!(end, Some(ProviderSignInEnd::Failed { .. })) {
                end = Some(ProviderSignInEnd::Canceled);
                SignInAttemptCancelStatus::Canceled
            } else {
                SignInAttemptCancelStatus::NotFound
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

// Ignore notices belonging to another login, including a token handoff with
// no id. A closed or overflowing stream cannot confirm the outcome.
async fn next_completion(
    notices: &mut mpsc::Receiver<LoginNotice>,
    login_id: &str,
) -> Option<LoginCompleted> {
    while let Some(LoginNotice::Completed(params)) = notices.recv().await {
        if read_login_id(params.get()).as_deref() == Some(login_id) {
            return read_codex_object(params.get());
        }
    }
    None
}

// The broker keeps its reservation during this bounded wait. A lost connection
// is not proof the callback stopped. A transient can instead confirm retirement.
async fn settle_callback(
    attempt: LoginAttempt,
    mut notices: mpsc::Receiver<LoginNotice>,
    id: Option<String>,
    expires: Instant,
) {
    let LoginAttempt {
        held,
        connection,
        check,
    } = attempt;
    let stopped = async move {
        if held.is_transient() {
            held.release().await
        } else {
            // This service may outlive the connection. Keep its enrollment
            // until the matching completion or the original provider bound.
            let _owner = held;
            std::future::pending().await
        }
    };
    tokio::pin!(stopped);
    // Cancellation removes the active login without joining its task. Reading
    // policy before the callback could confirm the old account instead.
    tokio::select! {
        biased;
        Some(_) = async {
            next_completion(&mut notices, id.as_deref()?).await
        } => check.confirm(None).await,
        Ok(()) = &mut stopped => check.release(),
        () = tokio::time::sleep_until(expires) => drop(check),
    }
    close(&connection).await;
}

// Cancel only the original id on the same supervisor. Use the primary when
// the detached connection closed, never a service looked up by path. Return
// the deadline for its completion, keeping the provider bound on a lost reply.
async fn cancel_unfinished_login(
    held: &HeldServiceOnHome,
    connection: &CodexAppServerConnection,
    login_id: &str,
    expires: Instant,
) -> Instant {
    let result = if connection.is_closed() {
        match held.service().connection() {
            Ok(primary) => send_cancel(&primary, login_id, expires).await,
            Err(error) => Err(error),
        }
    } else {
        send_cancel(connection, login_id, expires).await
    };
    if let Err(error) = result {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "an unfinished Codex sign-in could not be canceled"
        );
        return expires;
    }
    cancel_deadline(expires)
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
            CodexAccountSignInError::UnverifiedLogin
            | CodexAccountSignInError::TakesNoCode
            | CodexAccountSignInError::StatusUnreadable
            | CodexAccountSignInError::NoFinishedSignIn => Self::Internal(Box::new(error)),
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

// Keep the login id even if the challenge is unusable so the caller can settle it.
async fn start_login(
    connection: &CodexAppServerConnection,
    arm: ProviderSignInArm,
    cancellation: &CancellationToken,
    held: &HeldServiceOnHome,
) -> Result<Opening, DriverError> {
    let params = match arm {
        ProviderSignInArm::Browser => CodexLoginAccountParams::Chatgpt {},
        ProviderSignInArm::DeviceCode => CodexLoginAccountParams::ChatgptDeviceCode {},
    };
    let reply = match connection
        .request_guarded_start_within(
            ACCOUNT_LOGIN_START_METHOD,
            &params,
            CODEX_ACCOUNT_READ_TIMEOUT,
            &[cancellation, held.withdrawal()],
            Some(held),
        )
        .await
    {
        Ok(reply) => reply,
        Err(error @ CodexError::Unanswered { .. }) => {
            return Ok(Opening::Unconfirmed(error.into()));
        }
        Err(error) => return Err(read_start_refusal(error)),
    };
    let Some(id) = read_login_id(reply.get()) else {
        return Ok(Opening::Unconfirmed(
            CodexAccountSignInError::ReplyUnreadable.into(),
        ));
    };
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
    Ok(Opening::Identified {
        id,
        shown: shown.map_err(DriverError::from),
    })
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

// Neither the request nor the wait for a matching notice extends the original login.
fn cancel_deadline(expires: Instant) -> Instant {
    expires.min(Instant::now() + CODEX_ACCOUNT_READ_TIMEOUT)
}

// Cancels login `login_id`, answering whether Codex still ran it; one it no longer runs has ended
// on its own, and its completion says how.
async fn send_cancel(
    connection: &CodexAppServerConnection,
    login_id: &str,
    expires: Instant,
) -> Result<SignInAttemptCancelStatus, CodexError> {
    let reply = connection
        .request_within(
            ACCOUNT_LOGIN_CANCEL_METHOD,
            &CancelLoginAccountParams {
                login_id: login_id.to_owned(),
            },
            cancel_deadline(expires).saturating_duration_since(Instant::now()),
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
