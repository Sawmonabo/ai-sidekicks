//! Messages, wait results and reminders use the same queue and provider delivery path.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_artifact::staging::StagedAttachmentStore;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::SessionMessageDelivery;
use sidekicks_provider::port::run_state_publisher::RunStatePublisher;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, DeliveryNotes, NoteSubmission, SessionInboxMessage, SessionInboxRoute,
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::messaging::reminders::SessionReminderStore;
use sidekicks_session::messaging::waits::SessionWaitStore;
use sidekicks_session::readings::OpenSessions;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::armed_instant::ArmedInstant;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::followers::FollowerAttachment;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

use crate::daemon::artifact_methods::ArtifactMethods;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::session_services::SessionServices;
use crate::ipc::handlers::repo::actions::Actions;
use crate::orchestration::session_directory::SessionDirectory;
use crate::orchestration::session_messages::send::SessionSendError;
use crate::orchestration::session_messages::states::{SendMove, SendStates};
use crate::orchestration::session_messages::waits::PendingCalls;

pub(crate) mod composer;
mod inbox;
pub(crate) mod interrupt;
mod notes;
mod ownership;
pub(crate) mod paused;
pub(crate) mod peers;
mod recovery;
mod reminders;
pub(crate) mod send;
pub(crate) mod states;
pub(crate) mod waits;
pub(crate) mod webhooks;

/// A shared sender and intake for the providers' asynchronous delivery readings.
pub(crate) struct SessionMessageService {
    /// Shared with the callback host after its server key is available.
    pub(crate) peers: std::sync::OnceLock<Arc<crate::agent_tools::session::remote::Peers>>,
    /// Resolves hosted and terminal sessions to their current drivers.
    pub(crate) directory: Arc<SessionDirectory>,
    /// In-flight sends and their receiving turns, shared with the provider callbacks.
    pub(crate) states: SendStates,
    /// Removes delivery notes once a driver has taken them.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// Records updates across both sessions and wakes followers after a commit.
    pub(crate) log: Arc<EventLogService>,
    /// Appends a single session's delivery or tool update.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// Refreshes both sessions' previews after a message changes.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// Serialize sends and their receipt checks through admission, never through a local wait.
    pub(crate) submissions: KeyedLock<QueueItemId>,
    /// Orders handoffs, pause changes and queue drains for the same sessions.
    pub(crate) deliveries: Arc<KeyedLock<SessionId>>,
    /// Bound before queue recovery. A pending watch must use the same live hosting reader.
    pub(crate) request_actions: std::sync::OnceLock<Weak<Actions>>,
    transitions: Arc<KeyedLock<SessionId>>,
    open_sessions: Arc<OpenSessions>,
    sessions: Weak<ProviderSessions>,
    queue: Weak<sidekicks_queue::service::RunQueue>,
    waiting_for_writer: std::sync::Mutex<BTreeSet<SessionId>>,
    /// Interrupts an exchange without keeping the session controls alive.
    pub(crate) interventions: Weak<InterventionService>,
    /// Publishes a send's progress to followers of the calling run.
    pub(crate) run_states: Arc<dyn RunStatePublisher>,
    /// Ends outstanding message work when the daemon shuts down.
    pub(crate) stop: CancellationToken,
    staging: Arc<StagedAttachmentStore>,
    pipeline: Arc<sidekicks_artifact::validation::ArtifactPipeline>,
    attachments: Arc<dyn AttachmentResolver>,
    paths: (sidekicks_platforms::Spawner, std::path::PathBuf),
    alarm: ArmedInstant,
    arming: Mutex<()>,
    reminders: SessionReminderStore,
    /// Keeps waits recoverable after the calling tool returns or the daemon restarts.
    pub(crate) waits: SessionWaitStore,
    pending: PendingCalls,
    /// Shared with the provider hooks when the tool host registers before recovery.
    pub(crate) child_waits:
        std::sync::OnceLock<Arc<sidekicks_provider::callback_tools::tasks::BackgroundCalls>>,
    notes: notes::PendingNotes,
    // Advertise new context only after the event and its pending note commit together.
    _delivery_notes: FollowerAttachment,
    incoming: broadcast::Sender<SessionId>,
    own: Weak<Self>,
}

impl SessionMessageService {
    /// Build once for the local clients, tool host, and driver ports.
    pub(crate) fn new(
        directory: Arc<SessionDirectory>,
        artifacts: &ArtifactMethods,
        paths: (sidekicks_platforms::Spawner, std::path::PathBuf),
        database: &DatabaseFile,
        scheduler: Arc<Scheduler>,
        stop: CancellationToken,
        session: &SessionServices,
    ) -> Arc<Self> {
        let service = Arc::new_cyclic(|own| Self {
            peers: std::sync::OnceLock::new(),
            reminders: SessionReminderStore::new(
                Arc::clone(&directory.pool),
                Arc::clone(&database.writer),
            ),
            waits: SessionWaitStore::new(Arc::clone(&directory.pool), Arc::clone(&database.writer)),
            directory,
            writer: Arc::clone(&database.writer),
            log: Arc::clone(&database.event_log),
            stop,
            paths,
            staging: Arc::clone(&artifacts.staged_attachments),
            pipeline: Arc::clone(&artifacts.pipeline),
            attachments: artifacts.attachments.clone(),
            appender: Arc::clone(&session.appender),
            list_feed: Arc::clone(&session.list_feed),
            interventions: Arc::downgrade(&session.interventions),
            run_states: session.run_safety_holds.clone(),
            deliveries: Arc::new(KeyedLock::new()),
            request_actions: std::sync::OnceLock::new(),
            transitions: Arc::clone(session.changes.transition_lock()),
            submissions: KeyedLock::new(),
            open_sessions: Arc::clone(&session.open_sessions),
            sessions: Arc::downgrade(&session.provider_sessions),
            queue: Arc::downgrade(&session.queue),
            waiting_for_writer: std::sync::Mutex::default(),
            states: SendStates::default(),
            alarm: ArmedInstant::new(scheduler, "session reminders", "session reminders retry"),
            arming: Mutex::new(()),
            pending: PendingCalls::default(),
            child_waits: std::sync::OnceLock::new(),
            notes: notes::PendingNotes::default(),
            _delivery_notes: {
                let messages: Weak<Self> = own.clone();
                database.followers.follow_all(move |event| {
                    let kind = event.envelope.event_type();
                    let boundary = if kind == SessionEventType::WorkflowResultsPosted {
                        DeliveryBoundary::Prompt
                    } else if kind == SessionEventType::SessionConverted
                        && event.envelope.payload().contains_key("note")
                    {
                        DeliveryBoundary::Tool
                    } else {
                        return Ok(());
                    };
                    if let Some(messages) = messages.upgrade() {
                        messages.notes.mark(event.envelope.session_id(), boundary);
                    }
                    Ok(())
                })
            },
            incoming: broadcast::channel(64).0,
            own: own.clone(),
        });
        service.register_controls(session);
        service
    }

    /// A new message releases a long-running question's foreground call.
    pub(crate) async fn incoming(&self, session_id: SessionId) {
        let mut incoming = self.incoming.subscribe();
        if self.states.has_incoming(session_id) {
            return;
        }
        loop {
            match incoming.recv().await {
                Ok(session) if session != session_id => {}
                Err(broadcast::error::RecvError::Lagged(_))
                    if !self.states.has_incoming(session_id) => {}
                _ => return,
            }
        }
    }

    async fn advance(&self, mut change: SendMove) -> Result<(), SessionSendError> {
        if let Some(previous) = change.previous.take() {
            // Dropping the preceding move releases this one, including on a failed write.
            let _released = previous.await;
        }
        let context = &change.context;
        let receiver_run_id = if context.is_terminal_target {
            None
        } else {
            change
                .turn_record
                .as_deref()
                .and_then(|id| sidekicks_contracts::run::id::RunId::new(id).ok())
        };
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            match self.record_state(&change, receiver_run_id).await {
                Ok(false) => return Ok(()),
                Ok(true) => break,
                Err(error) if change.end.is_some() => {
                    // The original remains open. Retry the same answer after releasing
                    // both delivery holds, checking its durable id before any handoff.
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "retrying the original session reply"
                    );
                    if self
                        .stop
                        .run_until_cancelled(tokio::time::sleep(delay))
                        .await
                        .is_none()
                    {
                        return Ok(());
                    }
                    delay = (delay * 2).min(std::time::Duration::from_secs(30));
                }
                Err(error) => return Err(error),
            }
        }
        // The authenticated source computer consumes this answer via the
        // delivery receipt. Its scoped id is never a local reply address.
        if matches!(
            context.source,
            sidekicks_session::messaging::paused_queue::MessageSource::Remote(_)
        ) {
            return Ok(());
        }
        if context.waiting && change.state == SessionMessageState::Delivered {
            self.follow_delivery(
                &change.message_id,
                context,
                change.turn_record.clone().filter(|_| change.starts_turn),
            )
            .await?;
        }
        self.finish_wait(&change).await
    }
}

impl SessionMessageReadingPublisher for SessionMessageService {
    fn held_reminder(
        &self,
        session_id: SessionId,
        id: QueueItemId,
    ) -> futures::future::BoxFuture<'_, Result<Option<SessionMessageDelivery>, DriverError>> {
        Box::pin(async move {
            self.read_reminder(session_id, id)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        })
    }

    fn verify_event(
        &self,
        handoff: sidekicks_provider::port::session_message_reading_publisher::EventHandoff,
    ) -> futures::future::BoxFuture<'_, Result<bool, DriverError>> {
        Box::pin(async move {
            let session_id = handoff.session_id;
            let id = handoff.message_id.to_string();
            let Some(writes) = self
                .verify_destination(handoff)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?
            else {
                return Ok(false);
            };
            // Undo can take the lead while the driver reopens the conversation.
            if self
                .lead_release(session_id)
                .map_err(|error| DriverError::Internal(Box::new(error)))?
                .is_some()
            {
                return Err(DriverError::SessionTurnInFlight { session_id });
            }
            if self.stop.is_cancelled() || self.states.context(&id).is_none() {
                return Ok(false);
            }
            // Opening a provider is reversible. From this commit on, a crash can hide
            // an input write, so only a receipt may settle the watched request.
            if !writes.is_empty() {
                self.writer.write(writes).await.map_err(|error| {
                    let cause = sidekicks_ipc::registry::HandlerError::Internal(Box::new(error));
                    DriverError::Internal(Box::new(SessionSendError::RequestRefresh(cause)))
                })?;
            }
            Ok(true)
        })
    }

    fn route_inbox(
        &self,
        session_id: SessionId,
        message: Option<SessionInboxMessage>,
    ) -> futures::future::BoxFuture<'_, Result<SessionInboxRoute, DriverError>> {
        Box::pin(async move {
            self.stop
                .run_until_cancelled(std::pin::pin!(self.receive_inbox(session_id, message)))
                .await
                .unwrap_or(Ok(SessionInboxRoute::Consumed))
                .map_err(|error| DriverError::Internal(Box::new(error)))
        })
    }

    fn has_notes(&self, session_id: SessionId, boundary: DeliveryBoundary) -> bool {
        self.notes.has(session_id, boundary)
    }

    fn take_notes(
        &self,
        session_id: SessionId,
        submission: NoteSubmission,
    ) -> futures::future::BoxFuture<'_, Result<Option<DeliveryNotes<'_>>, DriverError>> {
        Box::pin(self.claim_notes(session_id, submission))
    }

    fn publish(&self, reading: SessionMessageReading) {
        let reading = if let SessionMessageReading::Arrived(arrival) = reading {
            let context = self.states.context(&arrival.message_id);
            if context
                .as_ref()
                .is_some_and(|context| context.target_session_id != arrival.session_id)
            {
                return;
            }
            if context.is_some_and(|context| context.source.peer_id().is_none()) {
                // An external event neither answers a wait nor starts a peer exchange.
                SessionMessageReading::Delivered {
                    message_id: arrival.message_id,
                    turn_record: None,
                }
            } else {
                crate::daemon::terminal_bridge::verify_arrival(&arrival);
                if let Some(run) = arrival.run_id {
                    self.track_chain(arrival.session_id, run, arrival.hop_chain.clone());
                }
                let _subscribers = self.incoming.send(arrival.session_id);
                SessionMessageReading::Arrived(arrival)
            }
        } else {
            reading
        };
        let Some(service) = self.own.upgrade() else {
            return;
        };
        let change = self.states.read(&reading, None);
        if change.is_none() {
            let SessionMessageReading::Arrived(arrival) = &reading else {
                return;
            };
            if self.states.context(&arrival.message_id).is_some() {
                return;
            }
        }
        tokio::spawn(async move {
            let result = match (change, reading) {
                (Some(change), _) => service.advance(change).await,
                (None, SessionMessageReading::Arrived(arrival)) => {
                    service.record_arrival(arrival).await
                }
                _ => return,
            };
            if let Err(error) = result {
                tracing::error!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not record a session message outcome"
                );
            }
        });
    }
}
