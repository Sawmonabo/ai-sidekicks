//! A single browser attempt. Its task owns the exchange and the completion event, so closing
//! the tab cannot interrupt a credential write. Replacement and sign-out wait for that task.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oauth2::RefreshToken;
use sidekicks_contracts::attention::{
    AttentionDeliveryMissing, AttentionMailAccountSignInCompletedPayload,
    AttentionMailAccountSignInResponse, AttentionMailSignInOutcome,
    AttentionMailSignInReason as Reason,
};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_mcp::oauth::redirect_receiver::{
    ATTEMPT_LIFETIME, AuthorizationResponse, CallbackAnswer, CallbackPath, REDEMPTION_BOUND,
    RedirectCallback, RedirectCallbackOwner, RedirectListener, RedirectReceiver, ResultPage,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::events::log_service::FollowStart;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::oauth::Exchange;
use super::{DigestError, EmailDigest, SIGN_IN_ACCOUNT, fingerprint, not_configured};
use crate::attention::delivery::MAIL_PASSWORD_ACCOUNT;
use crate::attention::delivery::digest::mail_server;

/// Serializes launches, replacements and stop so each attempt records its own completion first.
#[derive(Default)]
pub(super) struct SignIn {
    pending: Option<Attempt>,
    is_stopped: bool,
}

struct Attempt {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

struct BrowserReturn {
    callback: RedirectCallback,
    answer: oneshot::Sender<(ResultPage, RedirectReceiver)>,
}

struct CallbackOwner {
    sender: Mutex<Option<oneshot::Sender<BrowserReturn>>>,
    // Keep the listener alive while the receiver serves the page and closes itself.
    settled: Mutex<Option<RedirectReceiver>>,
}

impl EmailDigest {
    /// Starts the browser sign-in for the saved address. Refuses missing settings, other servers,
    /// or a sign-in this build or machine cannot start.
    pub async fn sign_in(
        self: &Arc<Self>,
    ) -> Result<AttentionMailAccountSignInResponse, DigestError> {
        let mut sign_in = self.microsoft.sign_in.lock().await;
        sign_in.cancel().await;
        let settings = self.settings().await?;
        let server = mail_server::resolve(&settings).map_err(not_configured)?;
        if !server.is_microsoft() {
            return Err(DomainError::new(
                "This mail server uses a password.",
                RefusalCode::AttentionDeliverySignInUnsupported,
            )
            .into());
        }
        let send_to = settings
            .send_to
            .ok_or_else(|| not_configured(AttentionDeliveryMissing::Address))?;
        if sign_in.is_stopped {
            return Err(launch_failure().into());
        }
        let client_id = self.microsoft.client_id.ok_or_else(|| {
            DomainError::new(
                "This build needs a Microsoft app registration to sign in.",
                RefusalCode::AttentionDeliverySignInFailed,
            )
        })?;

        // Read the head after the previous completion, before listening. Even a callback that
        // beats the desktop's subscription is read, and no old failure appears on a new attempt.
        let after_cursor = self
            .microsoft
            .log
            .read_follow_start(*DAEMON_SCOPE_SENTINEL_SESSION_ID, FollowStart::Newest)
            .await
            .map_err(|error| launch_failure().with_source(error))?;
        let listener = RedirectListener::bind(None, CallbackPath::Shared)
            .await
            .map_err(|error| launch_failure().with_source(error))?;
        let redirect = listener.redirect_address().url();
        if redirect.host_str() != Some("127.0.0.1") {
            return Err(launch_failure().into());
        }
        let (url, state, exchange) =
            self.microsoft
                .authorize(client_id, redirect.clone(), send_to.as_str());
        let (sender, callback) = oneshot::channel();
        let receiver = listener.receive(
            state.into_secret(),
            Arc::new(CallbackOwner {
                sender: Mutex::new(Some(sender)),
                settled: Mutex::default(),
            }),
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn(Arc::clone(self).settle_sign_in(
            send_to.as_str().to_owned(),
            exchange,
            receiver,
            callback,
            cancel.clone(),
        ));
        sign_in.pending = Some(Attempt { cancel, task });
        Ok(AttentionMailAccountSignInResponse {
            authorization_url: NonEmptyText::new(url.to_string()).expect("an absolute URL"),
            after_cursor,
        })
    }

    /// Cancels the browser and any active send, then forgets the sign-in and its outcome.
    /// A keychain or database failure is returned to the caller.
    pub async fn sign_out(&self) -> Result<(), DigestError> {
        let mut sign_in = self.microsoft.sign_in.lock().await;
        sign_in.cancel().await;
        let _guard = self.stop_attempt().await;
        if self.keychain.remove(SIGN_IN_ACCOUNT).await? {
            self.changed.notify_one();
            self.remove_outcome().await?;
        }
        self.microsoft.http.release();
        Ok(())
    }

    async fn settle_sign_in(
        self: Arc<Self>,
        send_to: String,
        exchange: Exchange,
        receiver: RedirectReceiver,
        callback: oneshot::Receiver<BrowserReturn>,
        cancel: CancellationToken,
    ) {
        let mut reply = None;
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Reason::Canceled),
            () = tokio::time::sleep(ATTEMPT_LIFETIME) => Err(Reason::Expired),
            returned = callback => match returned {
                Ok(BrowserReturn { callback, answer }) => {
                    reply = Some(answer);
                    self.redeem(&send_to, exchange, callback, &cancel).await
                }
                Err(_listener_closed) => Err(Reason::Failed),
            }
        };
        let page = if result.is_ok() {
            ResultPage::SignedIn
        } else {
            ResultPage::NotFinished
        };
        if let Err(error) = self.append_completion(result.err()).await {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "the mail sign-in completion could not be recorded"
            );
        }
        if let Some(answer) = reply
            && answer.send((page, receiver)).is_err()
        {
            tracing::debug!("the browser closed before the mail sign-in page was ready");
        }
    }

    async fn redeem(
        &self,
        address: &str,
        exchange: Exchange,
        callback: RedirectCallback,
        cancel: &CancellationToken,
    ) -> Result<(), Reason> {
        let AuthorizationResponse::Code(code) = callback.response else {
            return Err(Reason::Failed);
        };
        let exchange = async {
            let token = exchange
                .redeem(self, code, address, callback.issuer.as_deref())
                .await?;
            let guard = self.secrets.lock().await;
            let settings = self.settings().await.map_err(|error| {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the mail settings could not be read after sign-in"
                );
                Reason::Failed
            })?;
            if !settings
                .send_to
                .as_ref()
                .is_some_and(|current| current.as_str().eq_ignore_ascii_case(address))
                || !mail_server::resolve(&settings).is_ok_and(|server| server.is_microsoft())
            {
                return Err(Reason::Canceled);
            }
            Ok((token, guard))
        };
        let (token, _guard) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Reason::Canceled),
            result = tokio::time::timeout(REDEMPTION_BOUND, exchange) => {
                result.map_err(|_elapsed| Reason::Failed)??
            }
        };
        // Keychain writes run to completion even if the browser gives up or a sign-out arrives.
        self.keep_sign_in(address, token)
            .await
            .map_err(|error| keychain_failure(&error))?;
        self.changed.notify_one();
        Ok(())
    }

    async fn keep_sign_in(
        &self,
        address: &str,
        token: RefreshToken,
    ) -> Result<(), KeychainRefusal> {
        self.save_token(&fingerprint(address), token).await?;
        if let Err(error) = self.keychain.remove(MAIL_PASSWORD_ACCOUNT).await {
            if let Err(rollback) = self.keychain.remove(SIGN_IN_ACCOUNT).await {
                tracing::error!(
                    error = &rollback as &(dyn Error + 'static),
                    "the incomplete mail sign-in could not be removed"
                );
            }
            return Err(error);
        }
        Ok(())
    }

    async fn append_completion(&self, reason: Option<Reason>) -> Result<(), SessionEventEmitError> {
        let outcome = if reason.is_none() {
            AttentionMailSignInOutcome::Success
        } else {
            AttentionMailSignInOutcome::Failure
        };
        let event = SessionEvent::AttentionMailAccountSignInCompleted(
            AttentionMailAccountSignInCompletedPayload { outcome, reason },
        );
        let draft = SessionEventDraft::of_session(*DAEMON_SCOPE_SENTINEL_SESSION_ID, &event)?;
        SessionEventAppender::new(
            Arc::clone(&self.microsoft.log),
            SESSION_EVENT_VERSION.clone(),
        )
        .append(draft, SessionEventLinkage::default())
        .await?;
        Ok(())
    }
}

impl SignIn {
    /// Prevents new attempts before waiting for the current one to finish.
    pub(super) async fn stop(&mut self) {
        self.is_stopped = true;
        self.cancel().await;
    }

    async fn cancel(&mut self) {
        if let Some(attempt) = &mut self.pending {
            attempt.cancel.cancel();
            if let Err(error) = (&mut attempt.task).await {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "the mail sign-in task did not finish"
                );
            }
            self.pending = None;
        }
    }
}

impl RedirectCallbackOwner for CallbackOwner {
    fn answer(&self, callback: RedirectCallback) -> BoxFuture<'_, CallbackAnswer> {
        Box::pin(async move {
            let Some(sender) = lock(&self.sender).take() else {
                return CallbackAnswer::Reject;
            };
            let (answer, result) = oneshot::channel();
            if sender.send(BrowserReturn { callback, answer }).is_err() {
                return CallbackAnswer::Reject;
            }
            match result.await {
                Ok((page, receiver)) => {
                    *lock(&self.settled) = Some(receiver);
                    CallbackAnswer::Page(page)
                }
                Err(_ended) => CallbackAnswer::Page(ResultPage::NotFinished),
            }
        })
    }
}

fn launch_failure() -> DomainError {
    DomainError::new(
        "Microsoft sign-in could not start.",
        RefusalCode::AttentionDeliverySignInFailed,
    )
}

fn keychain_failure(error: &KeychainRefusal) -> Reason {
    tracing::warn!(
        error = error as &(dyn Error + 'static),
        "the mail account sign-in could not be saved"
    );
    match error.cause() {
        KeychainRefusalCause::Locked => Reason::Locked,
        KeychainRefusalCause::Unavailable => Reason::Unavailable,
    }
}
