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
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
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
use crate::rate_limits::thread_rate_limits;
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

pub(crate) use voices::thread_call_model;

type Answer = Result<VoiceCallStartResponse, DriverError>;

/// The live route, installed before the request is sent and removed when its service ends.
#[derive(Default)]
pub(crate) struct Calls(Mutex<Option<Arc<Active>>>);

struct Active {
    call: Arc<Call>,
    tasks: TaskTracker,
    route: Weak<Calls>,
    failure: Mutex<Option<NonEmptyText>>,
    thread: String,
    service: Arc<CodexService>,
    connection: Arc<CodexAppServerConnection>,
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

    fn speaking_voice(&self, account: ProviderAccountId) -> BoxFuture<'_, Option<NonEmptyText>> {
        Box::pin(async move { voices::selected_name(self, &account).await })
    }

    fn start_call(&self, request: CallRequest) -> BoxFuture<'_, Answer> {
        Box::pin(async move {
            let parts = self.parts()?;
            let view = self
                .sessions
                .views
                .conversation(request.session)
                .filter(|view| view.provider_account_id == request.account)
                .ok_or_else(|| no_live_session_refusal(request.session))?;
            // A browser reload can unsubscribe and resume the same thread on the
            // same socket. Keep its slot through dispatch and ask the actor whether
            // the previous reload actually finished.
            let (inbound, slot) = parts.slots.require_live_settled(request.session).await?;
            // Keep the admitted payer through the account reads and the offer's answer.
            let connection = view.service.connection()?;
            let _offer = view
                .service
                .hold_payer(&request.account, &connection)
                .map_err(|_| no_live_session_refusal(request.session))?;
            if view.service.is_coming_back()
                || view.service.dependencies().switching.held_login().is_some()
            {
                return Err(no_live_session_refusal(request.session).into());
            }
            let payment = view
                .service
                .current_payment(&request.account, &connection)
                .ok_or_else(|| no_live_session_refusal(request.session))?;
            let accounts = parts
                .ports
                .provider_accounts
                .require_port()
                .map_err(internal)?;
            let generation = accounts
                .read_credential_generation(request.account.clone())
                .await
                .map_err(DriverError::Internal)?;
            let folder = view
                .cwd
                .as_deref()
                .map_or(view.working_directory.as_path(), std::path::Path::new);
            let (sign_in, model, limits) = tokio::join!(
                read_codex_account(&connection, CODEX_ACCOUNT_READ_TIMEOUT),
                voices::call_model(&connection, folder),
                thread_rate_limits(&connection, &view.thread_id),
            );
            let current_generation = accounts
                .read_credential_generation(request.account.clone())
                .await
                .map_err(DriverError::Internal)?;
            let current = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id: None,
                reply,
            })
            .await?;
            if current.needs_repair
                || current.provider_account_id != request.account
                || current.thread_id != view.thread_id
                || !Arc::ptr_eq(&current.service, &view.service)
                || !Arc::ptr_eq(&current.connection?, &connection)
                || generation != current_generation
                || payment.is_cancelled()
                || view.service.dependencies().switching.held_login().is_some()
                || !view.service.serves_account(&request.account)
                || !Arc::ptr_eq(&connection, &view.service.connection()?)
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
                failure: Mutex::default(),
                thread: view.thread_id,
                service: view.service,
                connection,
                model: model.filter(|value| current.realtime_model.as_ref() == Some(value)),
                id,
                answer: Mutex::new(Some(answer)),
                turns: Mutex::default(),
                stopping: CancellationToken::new(),
                closed: CancellationToken::new(),
            });
            {
                let mut route = lock(&parts.voice_calls.0);
                if route.is_some() {
                    return Err(start_failed("A call is already in progress."));
                }
                *route = Some(Arc::clone(&active));
            }
            let mut pending = PendingOffer(Some(Arc::clone(&active)));
            let started = async {
                // An error frame can precede the RPC response. A successful offer needs both
                // the response and the SDP, while either failure ends the wait immediately.
                let acknowledge = async {
                    let accepted = active
                        .connection
                        .request_guarded_start(
                            THREAD_REALTIME_START_METHOD,
                            &params,
                            &[&payment, &active.stopping],
                        )
                        .await
                        .map_err(|error| refusal(error, RefusalCode::VoiceCallStartFailed));
                    // The actor delivers the SDP and must never wait for its own slot.
                    drop(slot);
                    accepted
                };
                let peer = async {
                    waiter
                        .await
                        .map_err(|_closed| start_failed("The call closed before it could start."))?
                };
                let (_, answer) = tokio::try_join!(acknowledge, peer)?;
                let confirmed = accounts
                    .read_credential_generation(request.account.clone())
                    .await
                    .map_err(DriverError::Internal)?;
                if confirmed != current_generation
                    || payment.is_cancelled()
                    || active.stopping.is_cancelled()
                    || active.service.is_coming_back()
                    || !active
                        .service
                        .serves_account_on(&request.account, &active.connection)
                    || !self
                        .sessions
                        .views
                        .conversation(request.session)
                        .is_some_and(|current| {
                            current.provider_account_id == request.account
                                && current.thread_id == active.thread
                                && Arc::ptr_eq(&current.service, &active.service)
                        })
                {
                    return Err(start_failed(
                        "The account or conversation changed. Try again.",
                    ));
                }
                Ok(answer)
            };
            let result = tokio::time::timeout(CODEX_REQUEST_TIMEOUT, started)
                .await
                .unwrap_or_else(|_| Err(timeout()));
            pending.0.take();
            if result.is_err() {
                let _stopped = parts
                    .tasks
                    .spawn(async move { active.cancel_offer().await })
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
            let result = active.stop(true).await;
            calls.remove(&active);
            result
        })
    }
}

// Keep the old route installed until its stop has finished. A late stop names only the
// thread, so it must not follow a second offer on that thread.
struct PendingOffer(Option<Arc<Active>>);

impl Drop for PendingOffer {
    fn drop(&mut self) {
        if let Some(active) = self.0.take() {
            let tasks = active.tasks.clone();
            tasks.spawn(async move { active.cancel_offer().await });
        }
    }
}

impl Active {
    async fn cancel_offer(self: &Arc<Self>) {
        if !self.stopping.is_cancelled() && !self.closed.is_cancelled() {
            if let Err(error) = self.stop(false).await {
                tracing::warn!(%error, "could not close a failed voice start");
            }
            self.finish(End::Stopped).await;
            if let Some(route) = self.route.upgrade() {
                route.remove(self);
            }
        }
    }

    // The stop reply only acknowledges submission. A started call can still be running,
    // even if the offer failed its final account check after the peer was accepted.
    async fn stop(&self, accepted: bool) -> Result<(), DriverError> {
        self.stopping.cancel();
        let result = self.send_stop().await;
        if self.closed.is_cancelled() {
            return Ok(());
        }
        result?;
        if accepted || self.call.has_started() {
            tokio::time::timeout(CODEX_REQUEST_TIMEOUT, self.closed.cancelled())
                .await
                .map_err(|_| timeout())?;
        }
        Ok(())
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

    fn finish(&self, end: End) -> impl Future<Output = ()> + Send + use<> {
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
        let closed = self.closed.clone();
        async move {
            if let Err(error) = settlement.await {
                tracing::error!(%error,"could not record a voice call's time");
            }
            closed.cancel();
        }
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

fn timeout() -> DriverError {
    DomainError::new(
        "The voice service did not answer in time.",
        RefusalCode::ProviderTimeout,
    )
    .into()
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
