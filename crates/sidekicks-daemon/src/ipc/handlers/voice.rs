//! Machine-wide voice selection and the session-bound transports a window can rejoin.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderLeg;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::voice::{
    VoiceAccountNotEntitledDetails, VoiceAccountNotEntitledReason, VoiceCallFrame, VoiceCallStart,
    VoiceCallStartRequest, VoiceCallStartResponse, VoiceCallStop, VoiceCallSubscribe,
    VoiceDictationFrame, VoiceDictationStart, VoiceDictationStartRequest, VoiceDictationStop,
    VoiceDictationSubscribe, VoiceDictationWrite, VoiceList, VoiceListResponse, VoiceState,
    VoiceStateSubscribe, VoiceStateUpdate,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_provider::account::observer::ProviderAccountObserver;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::provider_leg_unsupported;
use sidekicks_provider::voice::call::{Call, CallRequest, End};
use sidekicks_provider::voice::recording::{Recording, Stop};
use sidekicks_provider::voice::state::{VoiceActivity, VoiceOwner, VoiceSession};
use sidekicks_session::driver_resolution::{read_session_driver, resolve_admitted_account};
use sidekicks_session::idle_sleep::SessionIdleSleep;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;

use super::driver::{DriverMethodReadError, DriverMethodSources};
use crate::daemon::machine_settings::file::MachineSettingsFile;
use history::{SpokenLog, notice};

mod history;

/// Voice shares the existing account reader, event log and provider sessions.
pub(crate) struct VoiceMethods {
    /// The registered drivers and session directory.
    pub(crate) sources: Arc<DriverMethodSources>,
    /// The service-wide slots, also closed on purge and shutdown.
    pub(crate) activity: Arc<VoiceActivity>,
    /// Shared with close and purge so a start cannot follow an already closed session.
    pub(crate) transitions: Arc<KeyedLock<SessionId>>,
    /// Per-session holds for the life of a recording or call.
    pub(crate) sleep: Arc<SessionIdleSleep>,
    /// The user's picks at the time the action begins.
    pub(crate) settings: Arc<MachineSettingsFile>,
    /// The same git runner the session uses to locate its branch.
    pub(crate) git: sidekicks_workspace::git::process::GitRunner,
    /// Resolves an unpinned account.
    pub(crate) accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Owns renewal of the selected account's sign-in.
    pub(crate) observer: Arc<ProviderAccountObserver>,
    /// Notices and the two sides of a spoken exchange.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// Stores the time each call ran.
    pub(crate) writer: Arc<DatabaseWriter>,
}

struct Selection {
    provider: ProviderId,
    account: ProviderAccountId,
    driver: Arc<dyn ProviderDriver>,
}

fn internal(error: impl Into<Box<dyn Error + Send + Sync>>) -> HandlerError {
    HandlerError::Internal(error.into())
}

fn operation_ended() -> HandlerError {
    DomainError::new(
        "This voice operation is no longer active.",
        RefusalCode::VoiceNotOn,
    )
    .into()
}

impl VoiceMethods {
    async fn selected(&self, session: SessionId) -> Result<Selection, HandlerError> {
        let (provider, bound, driver) = read_session_driver::<DriverMethodReadError>(
            &self.sources.pool,
            &self.sources.providers,
            self.sources.read_damaged_from_sequence.as_ref(),
            session,
        )
        .await?;
        let account = resolve_admitted_account(&self.accounts, &provider, bound).await?;
        Ok(Selection {
            provider,
            account,
            driver,
        })
    }

    async fn require_dictation_entitlement(selection: &Selection) -> Result<(), HandlerError> {
        if let Some(leg) = selection.driver.dictation()
            && !leg.entitled(selection.account.clone()).await?
        {
            return Err(DomainError::new(
                "This account does not offer voice.",
                RefusalCode::VoiceAccountNotEntitled,
            )
            .with_detail(VoiceAccountNotEntitledDetails {
                reason: VoiceAccountNotEntitledReason::SignInKindNotEntitled,
                provider: selection.provider.clone(),
            })
            .into());
        }
        Ok(())
    }

    fn require_on(&self, session: SessionId) -> Result<(), HandlerError> {
        if self.activity.is_on(session) {
            return Ok(());
        }
        Err(DomainError::new("Voice is not on in this session.", RefusalCode::VoiceNotOn).into())
    }

    async fn update(&self, state: VoiceState) -> Result<VoiceState, HandlerError> {
        let _transition = match state.session_id {
            Some(session) => Some(self.transitions.acquire(session).await),
            None => None,
        };
        let mut work = self.activity.lifecycle.lock().await;
        let previous = lock(&self.activity.session).current();
        if previous == state.session_id {
            return Ok(state);
        }
        let mut notices = Vec::with_capacity(2);
        if let Some(session_id) = previous {
            notices.push(notice(
                session_id,
                SessionNotice::VoiceEnded { session_id },
            )?);
        }
        if let Some(session_id) = state.session_id {
            let session =
                read_session_state_through::<DriverMethodReadError>(&self.sources.pool, session_id)
                    .await?;
            if matches!(
                session,
                None | Some(SessionState::Closed | SessionState::PurgeRequested)
            ) {
                return Err(session_not_found(&session_id).into());
            }
            let selection = self.selected(session_id).await?;
            if selection.driver.voice_call().is_none() {
                Self::require_dictation_entitlement(&selection).await?;
            }
            let mode = self
                .settings
                .read()
                .await
                .map_err(internal)?
                .settings
                .voice
                .mode;
            notices.push(notice(
                session_id,
                SessionNotice::VoiceStarted { session_id, mode },
            )?);
        }
        work.finish(&self.activity).await?;
        self.appender
            .append_together(notices)
            .await
            .map_err(internal)?;
        lock(&self.activity.session).set(state.session_id);
        Ok(state)
    }

    async fn record(
        &self,
        request: VoiceDictationStartRequest,
        context: HandlerContext,
    ) -> Result<EmptyPayload, HandlerError> {
        let session = request.session_id;
        self.require_on(session)?;
        let selection = self.selected(session).await?;
        Self::require_dictation_entitlement(&selection).await?;
        let Selection {
            provider,
            account,
            driver,
        } = selection;
        driver
            .dictation()
            .ok_or_else(|| provider_leg_unsupported(&provider, ProviderLeg::Dictation))?;
        let language = self
            .settings
            .read()
            .await
            .map_err(internal)?
            .settings
            .voice
            .dictation_language
            .map(FreeFormText::into_string);
        // Waking can take the session transition lock, which a purge holds while closing voice.
        let hold = self.sleep.hold(session).await.map_err(internal)?;
        let mut work = self.activity.lifecycle.lock().await;
        self.require_on(session)?;
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        work.finish(&self.activity).await?;
        let (recording, request) = Recording::open(
            VoiceOwner::new(&context, request.operation_id),
            session,
            account,
            Arc::clone(&self.observer),
            language,
            self.git.clone(),
        );
        *lock(&self.activity.recording) = Some(recording);
        work.recording = Some(tokio::spawn(async move {
            let _hold = hold;
            let signal = request.stop.clone();
            let outlet = request.outlet.clone();
            let failure = driver
                .dictation()
                .expect("the recording checked the driver's leg")
                .record(request)
                .await;
            outlet.end(failure, *signal.borrow() == Stop::Cancel);
        }));
        Ok(EmptyPayload {})
    }

    async fn call(
        &self,
        request: VoiceCallStartRequest,
        context: HandlerContext,
    ) -> Result<VoiceCallStartResponse, HandlerError> {
        let device = context.calling_device("voice.call.start")?;
        let session = request.session_id;
        self.require_on(session)?;
        let Selection {
            provider,
            account,
            driver,
        } = self.selected(session).await?;
        let leg = driver
            .voice_call()
            .ok_or_else(|| provider_leg_unsupported(&provider, ProviderLeg::VoiceCall))?;
        let hold = self.sleep.hold(session).await.map_err(internal)?;
        let mut work = self.activity.lifecycle.lock().await;
        self.require_on(session)?;
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        work.finish(&self.activity).await?;
        let initial = self.initial_items(session).await?;
        let current = self.selected(session).await?;
        if current.account != account || !Arc::ptr_eq(&driver, &current.driver) {
            return Err(operation_ended());
        }
        let log = SpokenLog {
            session,
            provider,
            account: account.clone(),
            device,
            _hold: hold,
            appender: Arc::clone(&self.appender),
            writer: Arc::clone(&self.writer),
            prices: Arc::clone(&self.sources.price_list),
        };
        let owner = VoiceOwner::new(&context, request.operation_id);
        let call = Arc::new(Call::new(owner, session, Box::new(log)));
        let result = leg
            .start_call(CallRequest {
                session,
                offer: request.offer_sdp,
                account,
                initial,
                call: Arc::clone(&call),
            })
            .await;
        if result.is_err() {
            call.end(End::Stopped).await.map_err(internal)?;
        } else {
            work.call = Some((Arc::clone(&call), driver));
            // The start token remains a child of this connection after the reply. If the
            // window disappears even before it subscribes, close only its own provider call.
            let activity = Arc::clone(&self.activity);
            tokio::spawn(async move {
                tokio::select! {
                    () = call.wait_for_end() => return,
                    () = context.cancellation.cancelled() => {}
                }
                let mut work = activity.lifecycle.lock().await;
                if work
                    .call
                    .as_ref()
                    .is_some_and(|(active, _)| Arc::ptr_eq(active, &call))
                    && let Err(error) = work.finish_call().await
                {
                    tracing::warn!(
                        error = &error as &dyn Error,
                        "could not end a disconnected call"
                    );
                }
            });
        }
        Ok(result?)
    }
}

/// Registers the ten voice methods. A disconnected request does not cancel a half-finished
/// switch, lose a call's owner or leave a provider waiting on a missing peer.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    methods: Arc<VoiceMethods>,
) -> Result<(), RegistrationError> {
    let updates = Arc::clone(&methods);
    builder.register::<VoiceStateUpdate, _>(move |request, _| {
        let updates = Arc::clone(&updates);
        async move {
            tokio::spawn(async move { updates.update(request).await })
                .await
                .map_err(internal)?
        }
        .boxed()
    })?;
    let state = Arc::clone(&methods.activity.session);
    builder.register_subscription::<VoiceStateSubscribe, _>(move |_, _, subscription_id| {
        let state = Arc::clone(&state);
        async move {
            let feed: Box<dyn Feed<Emission = VoiceState>> =
                Box::new(VoiceSession::subscribe(state).await?);
            Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
        }
        .boxed()
    })?;
    let start = Arc::clone(&methods);
    builder.register::<VoiceDictationStart, _>(move |request, context| {
        let start = Arc::clone(&start);
        async move { start.record(request, context).await }.boxed()
    })?;
    let activity = Arc::clone(&methods.activity);
    builder.register_ordered::<VoiceDictationWrite, _, _, _>(
        move |context, request| {
            let mut held = lock(&activity.recording);
            if let Some(recording) = held.as_mut()
                && recording.owner.resume(context, &request.operation_id)
            {
                return recording.admit(request);
            }
            Ok(None)
        },
        |ack| {
            async move {
                if let Some(ack) = ack {
                    let _recording_ended = ack.await;
                }
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    let stop = Arc::clone(&methods.activity);
    builder.register_ordered::<VoiceDictationStop, _, _, _>(
        move |context, request| {
            let mut held = lock(&stop.recording);
            if let Some(recording) = held.as_mut()
                && recording.owner.resume(context, &request.operation_id)
            {
                recording.stop(request.cancel);
                return Ok(Some(recording.settled()));
            }
            Ok(None)
        },
        |settled| {
            async move {
                if let Some(settled) = settled {
                    settled.await?;
                }
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    let activity = Arc::clone(&methods.activity);
    builder.register_subscription::<VoiceDictationSubscribe, _>(
        move |request, context, subscription_id| {
            let activity = Arc::clone(&activity);
            async move {
                let mut held = lock(&activity.recording);
                let recording = held.as_mut().ok_or_else(operation_ended)?;
                if !recording.owner.resume(&context, &request.operation_id) {
                    return Err(operation_ended());
                }
                let feed: Box<dyn Feed<Emission = VoiceDictationFrame>> =
                    Box::new(recording.subscribe());
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let start = Arc::clone(&methods);
    builder.register::<VoiceCallStart, _>(move |request, context: HandlerContext| {
        let start = Arc::clone(&start);
        async move {
            tokio::spawn(async move { start.call(request, context).await })
                .await
                .map_err(internal)?
        }
        .boxed()
    })?;
    let stop = Arc::clone(&methods.activity);
    builder.register::<VoiceCallStop, _>(move |request, context| {
        let activity = Arc::clone(&stop);
        async move {
            tokio::spawn(async move {
                let mut work = activity.lifecycle.lock().await;
                if work
                    .call
                    .as_ref()
                    .is_some_and(|(call, _)| call.owner.owns(&context, &request.operation_id))
                {
                    work.finish_call().await?;
                }
                Ok::<_, HandlerError>(())
            })
            .await
            .map_err(internal)??;
            Ok(EmptyPayload {})
        }
        .boxed()
    })?;
    let activity = Arc::clone(&methods.activity);
    builder.register_subscription::<VoiceCallSubscribe, _>(
        move |request, context, subscription_id| {
            let activity = Arc::clone(&activity);
            async move {
                let work = activity.lifecycle.lock().await;
                let (call, _) = work
                    .call
                    .as_ref()
                    .filter(|(call, _)| call.owner.owns(&context, &request.operation_id))
                    .ok_or_else(operation_ended)?;
                let feed: Box<dyn Feed<Emission = VoiceCallFrame>> = Box::new(call.subscribe());
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    builder.register::<VoiceList, _>(move |request, _| {
        let methods = Arc::clone(&methods);
        async move {
            let driver = methods.sources.providers.lookup(&request.provider)?;
            let leg = driver.voice_call().ok_or_else(|| {
                provider_leg_unsupported(&request.provider, ProviderLeg::VoiceCall)
            })?;
            Ok(VoiceListResponse {
                selected_name: leg.speaking_voice(request.account_id).await,
            })
        }
        .boxed()
    })
}
