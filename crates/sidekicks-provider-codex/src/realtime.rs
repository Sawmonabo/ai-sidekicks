//! A spoken call belongs to the exact service and thread that answer its offer. The peer is
//! the window. Neither audio nor an account credential travels with the peer descriptions.

use std::sync::{Arc, Mutex, Weak};

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::voice::VoiceCallStartResponse;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{
    provider_failure_refusal, session_process_unavailable,
};
use sidekicks_provider::voice::call::{Call, CallRequest, End};
use sidekicks_provider::voice::{VoiceCallLeg, VoiceProvider};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    THREAD_REALTIME_START_METHOD, THREAD_REALTIME_STOP_METHOD, ThreadRealtimeStartParams,
    ThreadRealtimeStopParams,
};
use crate::auth_status::{CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account};
use crate::lifecycle::{CodexDriver, internal};
use crate::service::command::catalog::CatalogLogin;
use crate::service::supervisor::CodexService;
use crate::session::calls::call_codex_session;
use crate::session::errors::{CodexError, read_codex_failure_words};
use crate::session::inbound::CodexSessionCall;
use crate::session::slots::no_live_session_refusal;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};
use crate::usage_limit_signal::classify_codex_usage_limit_signal;
use spoken_turns::SpokenTurns;

mod frames;
mod spoken_turns;
mod voices;

pub(crate) use spoken_turns::{contains_handoff, delegation};
pub(crate) use voices::thread_call_model;

/// All call operations and events, including extensions not recognized by this driver.
pub(crate) fn is_realtime_method(method: &str) -> bool {
    method.starts_with("thread/realtime/")
}

type Answer = Result<VoiceCallStartResponse, DriverError>;

/// The live route, installed before the request is sent and removed when its service ends.
#[derive(Default)]
pub(crate) struct Calls(Mutex<Option<Arc<Active>>>);

#[derive(Default)]
enum Settlement {
    #[default]
    Open,
    Failed(NonEmptyText),
    Claimed,
}

struct Active {
    call: Arc<Call>,
    tasks: TaskTracker,
    route: Weak<Calls>,
    settlement: Mutex<Settlement>,
    thread: String,
    service: Arc<CodexService>,
    connection: Arc<CodexAppServerConnection>,
    login: CatalogLogin,
    registration: tokio::sync::watch::Receiver<()>,
    model: Option<String>,
    id: String,
    answer: Mutex<Option<oneshot::Sender<Answer>>>,
    turns: Mutex<SpokenTurns>,
    stopping: CancellationToken,
    closed: CancellationToken,
}

impl VoiceProvider for CodexDriver {
    fn voice_call(&self) -> Option<&dyn VoiceCallLeg> {
        Some(self)
    }
}

impl VoiceCallLeg for CodexDriver {
    fn minute_rate(&self, model: &str) -> Option<u64> {
        voices::minute_rate(model)
    }

    fn speaking_voice(
        &self,
        account: ProviderAccountId,
        conversation: Option<(SessionId, String)>,
    ) -> BoxFuture<'_, Option<NonEmptyText>> {
        Box::pin(async move { voices::selected_name(self, &account, conversation).await })
    }

    fn start_call(&self, request: CallRequest) -> BoxFuture<'_, Answer> {
        Box::pin(async move {
            let parts = self.parts()?;
            let account = request.call.owner.binding.account_id.clone();
            let view = self
                .sessions
                .views
                .conversation(request.session)
                .filter(|view| {
                    view.provider_account_id == account && view.thread_id == request.conversation
                })
                .ok_or_else(|| no_live_session_refusal(request.session))?;
            // A browser reload can unsubscribe and resume the same thread on the
            // same socket. Keep its slot through dispatch and ask the actor whether
            // the previous reload actually finished.
            let (inbound, slot) = parts.slots.require_live_settled(request.session).await?;
            // Keep the admitted payer through the account reads and the offer's answer.
            let connection = view.service.connection()?;
            let _offer = view
                .service
                .hold_payer(&account, &connection)
                .map_err(|error| session_process_unavailable(request.session).with_source(error))?;
            if view.service.is_coming_back()
                || view.service.dependencies().switching.held_login().is_some()
            {
                return Err(no_live_session_refusal(request.session).into());
            }
            let login = CatalogLogin::capture(&view.service, &connection)?;
            let accounts = parts
                .ports
                .provider_accounts
                .require_port()
                .map_err(internal)?;
            // A handed browser login may still be using the previous workspace on the
            // same service. In-memory keys are identified by their own admission guard.
            let generation = if view.service.uses_handed_login()
                && !view
                    .service
                    .dependencies()
                    .switching
                    .uses_key(&view.service, &account)
            {
                tokio::time::timeout(
                    CODEX_REQUEST_TIMEOUT,
                    login.verified_generation(&view.service, &account, None),
                )
                .await
                .map_err(elapsed)??
            } else {
                accounts
                    .read_credential_generation(account.clone())
                    .await
                    .map_err(DriverError::Internal)?
            };
            if generation != request.call.owner.binding.credential_generation
                || request.call.owner.disconnected().is_cancelled()
                || view.registration.has_changed().is_err()
            {
                return Err(no_live_session_refusal(request.session).into());
            }
            let folder = view
                .cwd
                .as_deref()
                .map_or(view.working_directory.as_path(), std::path::Path::new);
            let (sign_in, model, limits) = tokio::join!(
                read_codex_account(&connection, CODEX_ACCOUNT_READ_TIMEOUT),
                voices::call_model(&connection, folder),
                parts
                    .rate_limits
                    .thread_rate_limits(&view.service, &connection, &view.thread_id),
            );
            let current = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id: None,
                reply,
            })
            .await?;
            let current_generation = accounts
                .read_credential_generation(account.clone())
                .await
                .map_err(DriverError::Internal)?;
            if current.needs_repair
                || current.provider_account_id != account
                || current.thread_id != view.thread_id
                || !Arc::ptr_eq(&current.service, &view.service)
                || !Arc::ptr_eq(&current.connection?, &connection)
                || generation != current_generation
                || login.verify(&view.service).is_err()
                || view.registration.has_changed().is_err()
                || view.service.dependencies().switching.held_login().is_some()
                || !view.service.serves_account_on(&account, &connection)
            {
                return Err(start_failed(
                    "The account or conversation changed. Try again.",
                ));
            }
            match sign_in? {
                CodexAccountReading::SignedIn { .. } => {}
                CodexAccountReading::SignedOut => {
                    return Err(DomainError::new(
                        "Sign in to start a call.",
                        RefusalCode::ProviderAccountNotAuthenticated,
                    )
                    .into());
                }
                CodexAccountReading::Unreadable => {
                    return Err(start_failed(
                        "Codex couldn't confirm the sign-in. Try again.",
                    ));
                }
            }
            if let Some(observed) = limits
                && let Some(signal) = classify_codex_usage_limit_signal(
                    &observed,
                    view.provider_account_id,
                    generation,
                )
                && let Some(boundary) = signal.reset_boundary
                && boundary.resets_at.as_str() > WireInstant::now().as_str()
            {
                return Err(DomainError::new(
                    "The account's allowance is spent.",
                    RefusalCode::ProviderAccountAllowanceExhausted,
                )
                .into());
            }
            view.service
                .check_takes_new_work(THREAD_REALTIME_START_METHOD)?;
            let initial = request
                .initial
                .into_iter()
                .map(|item| {
                    let role = if item.assistant { "assistant" } else { "user" };
                    json!({"role":role,"text":item.text})
                })
                .collect::<Vec<_>>();
            let id = mint_uuid_v7().to_string();
            let params: ThreadRealtimeStartParams = serde_json::from_value(json!({
                "threadId": view.thread_id,
                "outputModality": "audio",
                "version": "v3",
                "transport": {"type": "webrtc", "sdp": request.offer.as_str()},
                "clientManagedHandoffs": true,
                "includeStartupContext": false,
                "initialItems": initial,
                "realtimeSessionId": id,
            }))
            .map_err(|error| start_failed(error.to_string()))?;
            let (answer, waiter) = oneshot::channel();
            let active = Arc::new(Active {
                call: request.call,
                tasks: parts.tasks.clone(),
                route: Arc::downgrade(&parts.voice_calls),
                settlement: Mutex::default(),
                thread: view.thread_id,
                service: view.service,
                connection,
                login,
                registration: view.registration,
                model: model.filter(|value| current.realtime_model.as_ref() == Some(value)),
                id,
                answer: Mutex::new(Some(answer)),
                turns: Mutex::default(),
                stopping: CancellationToken::new(),
                closed: CancellationToken::new(),
            });
            if !active.live() {
                return Err(no_live_session_refusal(request.session).into());
            }
            {
                let mut route = lock(&parts.voice_calls.0);
                if route.is_some() {
                    return Err(start_failed("A call is already in progress."));
                }
                *route = Some(Arc::clone(&active));
            }
            let mut pending = PendingOffer {
                active: Some(Arc::clone(&active)),
                accepted: false,
            };
            let monitor = Arc::clone(&active);
            parts
                .tasks
                .spawn(async move { monitor.watch_login().await });
            let started = async {
                // An error frame can precede the RPC response. A successful offer needs both
                // the response and the SDP, while either failure ends the wait immediately.
                let acknowledge = async {
                    let accepted = active
                        .connection
                        .request_guarded_start(
                            THREAD_REALTIME_START_METHOD,
                            &params,
                            &active.guards(),
                        )
                        .await
                        .map_err(|error| refusal(error, RefusalCode::VoiceCallStartFailed));
                    // The actor delivers the SDP and must never wait for its own slot.
                    drop(slot);
                    pending.accepted = accepted.is_ok();
                    accepted
                };
                let peer = async {
                    tokio::select! {
                        // If the owner leaves in flight, keep the start receipt so cleanup
                        // knows whether to wait for the queued operation to close.
                        () = active.call.owner.disconnected().cancelled() => Ok(None),
                        result = waiter => result
                            .map_err(|_closed| start_failed("The call closed before it could start."))?
                            .map(Some),
                    }
                };
                let (_, answer) = tokio::try_join!(acknowledge, peer)?;
                let answer = answer.ok_or_else(|| start_failed("The call was disconnected."))?;
                let confirmed = accounts
                    .read_credential_generation(account.clone())
                    .await
                    .map_err(DriverError::Internal)?;
                if confirmed != current_generation || !active.live() {
                    return Err(start_failed(
                        "The account or conversation changed. Try again.",
                    ));
                }
                Ok(answer)
            };
            let result = tokio::time::timeout(CODEX_REQUEST_TIMEOUT, started)
                .await
                .unwrap_or_else(|error| Err(elapsed(error)));
            pending.active.take();
            let accepted = pending.accepted;
            if result.is_err() {
                let _stopped = parts
                    .tasks
                    .spawn(async move { active.cancel_offer(accepted).await })
                    .await;
            }
            result
        })
    }

    fn stop_call(&self, session: SessionId) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let calls = &self.parts()?.voice_calls;
            let active = lock(&calls.0)
                .clone()
                .filter(|active| active.call.session == session);
            let Some(active) = active else { return Ok(()) };
            // A disappearing request must not strand the route partway through a stop.
            let tasks = active.tasks.clone();
            tasks
                .spawn(async move { active.stop(true).await })
                .await
                .map_err(internal)?
        })
    }
}

// Keep the old route installed until its stop has finished. A late stop names only the
// thread, so it must not follow a second offer on that thread.
struct PendingOffer {
    active: Option<Arc<Active>>,
    // An acknowledged start is queued even when its SDP hasn't arrived yet.
    accepted: bool,
}

impl Drop for PendingOffer {
    fn drop(&mut self) {
        if let Some(active) = self.active.take() {
            let accepted = self.accepted;
            let tasks = active.tasks.clone();
            tasks.spawn(async move { active.cancel_offer(accepted).await });
        }
    }
}

impl Active {
    fn live(&self) -> bool {
        !self.stopping.is_cancelled() && self.authorized()
    }

    fn authorized(&self) -> bool {
        !self.call.owner.disconnected().is_cancelled()
            && self.registration.has_changed().is_ok()
            && !self.service.is_coming_back()
            && self.login.verify(&self.service).is_ok()
            && self
                .service
                .serves_account_on(&self.call.owner.binding.account_id, &self.connection)
    }

    fn guards(&self) -> Vec<&CancellationToken> {
        let mut guards = self.login.guards(true);
        guards.extend([self.call.owner.disconnected(), &self.stopping]);
        guards
    }

    // Cancel only this operation. The daemon's existing disconnect owner serializes the
    // stop with subsequent microphone gestures and leaves the coding session running.
    async fn watch_login(&self) {
        let mut registration = self.registration.clone();
        let guards = self.login.guards(true);
        let revoked = guards.into_iter().map(|token| Box::pin(token.cancelled()));
        tokio::select! {
            biased;
            () = self.stopping.cancelled() => return,
            _ = futures::future::select_all(revoked) => {}
            _ = registration.changed() => {}
        }
        self.call.owner.disconnected().cancel();
    }

    // Exactly one local sender owns the thread-only stop, including when an answer
    // fails concurrently. Keep its route until that sender returns.
    fn begin_stop(self: &Arc<Self>, failure: Option<NonEmptyText>) -> bool {
        let Some(route) = self.route.upgrade() else {
            return false;
        };
        let current = lock(&route.0);
        if !current
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, self))
        {
            return false;
        }
        if let Some(message) = failure {
            let mut settlement = lock(&self.settlement);
            if matches!(*settlement, Settlement::Open) {
                self.answer(Err(start_failed(message.as_str())));
                *settlement = Settlement::Failed(message);
            }
        }
        if self.stopping.is_cancelled() {
            return false;
        }
        self.stopping.cancel();
        true
    }

    async fn cancel_offer(self: &Arc<Self>, accepted: bool) {
        if self.stop(accepted).await.is_err() {
            tracing::warn!("could not close a failed voice start");
        }
    }

    async fn stop(self: &Arc<Self>, accepted: bool) -> Result<(), DriverError> {
        if self.begin_stop(None) {
            return self.complete_stop(accepted).await;
        }
        // The first sender owns both bounded waits. A joining End must not
        // settle the call itself while that sender is still awaiting a reply.
        if self.stopping.is_cancelled() {
            self.call.wait_for_end().await;
        }
        if self.closed.is_cancelled() {
            Ok(())
        } else {
            Err(timeout().into())
        }
    }

    async fn complete_stop(self: &Arc<Self>, accepted: bool) -> Result<(), DriverError> {
        let result = self.stop_original(accepted).await;
        if let Some(settlement) = self.settle(End::Stopped) {
            // A local deadline releases the media hold without confirming close.
            settlement.await;
        } else {
            self.call.wait_for_end().await;
        }
        if let Some(route) = self.route.upgrade() {
            route.remove(self);
        }
        if self.closed.is_cancelled() {
            Ok(())
        } else {
            result
        }
    }

    // The stop reply only acknowledges submission. A started call can still be running,
    // even if the offer failed its final account check after the peer was accepted.
    async fn stop_original(&self, accepted: bool) -> Result<(), DriverError> {
        if self.closed.is_cancelled() {
            return Ok(());
        }
        let result = self.send_stop().await;
        if self.closed.is_cancelled() {
            return Ok(());
        }
        if accepted || self.call.has_started() {
            // A runtime failure may already be closing, even if a subsequent
            // stop was refused. Only a native close confirms the old route is done.
            let closed = self.wait_for_close().await;
            if closed.is_err() {
                result?;
            }
            return closed;
        }
        result?;
        Ok(())
    }

    async fn wait_for_close(&self) -> Result<(), DriverError> {
        tokio::time::timeout(CODEX_REQUEST_TIMEOUT, self.closed.cancelled())
            .await
            .map_err(elapsed)
    }

    async fn send_stop(&self) -> Result<(), CodexError> {
        self.connection
            .request(
                THREAD_REALTIME_STOP_METHOD,
                &ThreadRealtimeStopParams {
                    thread_id: self.thread.clone(),
                },
            )
            .await?;
        Ok(())
    }

    fn answer(&self, result: Answer) {
        if let Some(waiter) = lock(&self.answer).take() {
            let _disconnected = waiter.send(result);
        }
    }

    // Called under the route lock. A native close can arrive while the
    // sender still awaits submission. Neither path waits on the receiving actor.
    fn finish(self: &Arc<Self>, end: End, tasks: &TaskTracker) {
        let local_stop = self.stopping.is_cancelled();
        let Some(settlement) = self.settle(end) else {
            return;
        };
        self.closed.cancel();
        let active = Arc::clone(self);
        tasks.spawn(async move {
            settlement.await;
            if !local_stop && let Some(route) = active.route.upgrade() {
                route.remove(&active);
            }
        });
    }

    fn settle(&self, end: End) -> Option<impl Future<Output = ()> + Send + use<>> {
        let end = match std::mem::replace(&mut *lock(&self.settlement), Settlement::Claimed) {
            Settlement::Open => end,
            Settlement::Failed(message) => End::Error(message),
            Settlement::Claimed => return None,
        };
        let message = match &end {
            End::Error(message) => message.as_str(),
            End::Closed(Some(reason)) => reason,
            End::Stopped | End::Closed(None) => {
                "The voice service closed before the call could start."
            }
        };
        self.stopping.cancel();
        self.answer(Err(start_failed(message)));
        let settlement = self.call.end(end);
        Some(async move {
            if let Err(error) = settlement.await {
                tracing::error!(%error,"could not record a voice call's time");
            }
        })
    }
}

impl Calls {
    fn remove(&self, active: &Arc<Active>) {
        drop(lock(&self.0).take_if(|held| Arc::ptr_eq(held, active)));
    }
}

fn start_failed(message: impl Into<String>) -> DriverError {
    DomainError::new(message, RefusalCode::VoiceCallStartFailed).into()
}

fn elapsed(error: tokio::time::error::Elapsed) -> DriverError {
    timeout().with_source(error).into()
}

fn timeout() -> DomainError {
    DomainError::new(
        "The voice service did not answer in time.",
        RefusalCode::ProviderTimeout,
    )
}

fn refusal(error: CodexError, code: RefusalCode) -> DriverError {
    if matches!(error, CodexError::Unanswered { .. }) {
        return error.into();
    }
    let words = read_codex_failure_words(&error);
    let code = if let CodexError::ProviderRequest { data, .. } = &error {
        match data
            .as_deref()
            .and_then(|data| data.get("codexErrorInfo"))
            .and_then(Value::as_str)
        {
            Some("usageLimitExceeded") => RefusalCode::ProviderAccountAllowanceExhausted,
            Some("unauthorized") => RefusalCode::ProviderAccountNotAuthenticated,
            _ => code,
        }
    } else {
        code
    };
    provider_failure_refusal(
        &DESCRIPTOR.provider_id(),
        "The voice service could not answer.",
        code,
        words
            .as_ref()
            .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
        error,
    )
    .into()
}
