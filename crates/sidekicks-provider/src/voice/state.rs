//! Voice is on in at most one session, until the daemon next starts.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::voice::VoiceState;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::{HandlerContext, HandlerError, TransportId};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::{LatestValueFeed, LatestValueOutlets};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::call::{Call, End};
use super::recording::Recording;
use crate::driver::contract::{ProviderDriver, error::DriverError};

/// An operation belongs to one window on one transport. Windows can share a transport.
pub struct VoiceOwner {
    operation: ClientUuid,
    transport: TransportId,
    device: Option<DeviceId>,
    disconnected: CancellationToken,
}

impl VoiceOwner {
    /// Capture the connection the gateway authenticated for the start.
    pub fn new(context: &HandlerContext, operation: ClientUuid) -> Self {
        Self {
            operation,
            transport: context.transport_id,
            device: context.device_id.clone(),
            disconnected: context.cancellation.clone(),
        }
    }

    /// A delayed stop must never end a replacement call, even in the same session.
    pub fn owns(&self, context: &HandlerContext, operation: &ClientUuid) -> bool {
        self.transport == context.transport_id && self.operation == *operation
    }

    /// A recording may continue on another connection only after the old one has closed.
    pub fn resume(&mut self, context: &HandlerContext, operation: &ClientUuid) -> bool {
        if self.owns(context, operation) {
            return true;
        }
        if self.operation != *operation
            || !self.disconnected.is_cancelled()
            || self.device.is_none()
            || self.device != context.device_id
        {
            return false;
        }
        self.transport = context.transport_id;
        self.disconnected = context.cancellation.clone();
        true
    }
}

/// Last committed voice notice and its live readers.
#[derive(Default)]
pub struct VoiceSession {
    session: Option<SessionId>,
    outlets: LatestValueOutlets<VoiceState>,
}

impl VoiceSession {
    /// The session whose message box currently accepts speech.
    pub fn current(&self) -> Option<SessionId> {
        self.session
    }

    /// Publishes a completed move, start or stop.
    pub fn set(&mut self, session_id: Option<SessionId>) {
        self.session = session_id;
        self.outlets.send(&VoiceState { session_id });
    }

    /// Begins with the current state and follows its replacements.
    pub async fn subscribe(
        state: Arc<Mutex<Self>>,
    ) -> Result<impl Feed<Emission = VoiceState>, HandlerError> {
        LatestValueFeed::open(move |outlet| async move {
            let id = {
                let mut held = lock(&state);
                outlet.send(VoiceState {
                    session_id: held.session,
                });
                held.outlets.attach(outlet)
            };
            Ok(move || lock(&state).outlets.detach(id))
        })
        .await
    }
}

/// The single machine-wide pair of slots. Taking the lifecycle lock leaves ordered intake
/// available while a start opens its service, and while the last words arrive on a stop.
#[derive(Default)]
pub struct VoiceActivity {
    /// The session every window follows.
    pub session: Arc<Mutex<VoiceSession>>,
    /// Replaced only after the previous recording has settled.
    pub recording: Mutex<Option<Recording>>,
    /// Orders starts, stops, notices, moves and session removal.
    pub lifecycle: tokio::sync::Mutex<VoiceWork>,
}

/// The owners of an active recording or call.
#[derive(Default)]
pub struct VoiceWork {
    /// A recording's task ends after the last words or the closing deadline.
    pub recording: Option<tokio::task::JoinHandle<()>>,
    /// The last call, retained for a reconnect until another call replaces it.
    pub call: Option<(Arc<Call>, Arc<dyn ProviderDriver>)>,
}

impl VoiceActivity {
    /// Refuses starts outside the session the person selected.
    pub fn is_on(&self, session: SessionId) -> bool {
        lock(&self.session).current() == Some(session)
    }

    /// A closing session or daemon drops its activity before the provider goes away.
    pub async fn close(&self, session: Option<SessionId>) -> Result<(), DriverError> {
        let mut work = self.lifecycle.lock().await;
        if session.is_some_and(|session| !self.is_on(session)) {
            return Ok(());
        }
        work.finish(self).await?;
        lock(&self.session).set(None);
        Ok(())
    }
}

impl VoiceWork {
    /// Waits for the previous recording's final words even if its requester disconnected.
    async fn finish_recording(&mut self, activity: &VoiceActivity) -> Result<(), DriverError> {
        if let Some(recording) = lock(&activity.recording).as_mut() {
            recording.stop(false);
        }
        if let Some(task) = &mut self.recording {
            let result = task.await;
            self.recording = None;
            result.map_err(|error| DriverError::Internal(error.into()))?;
        }
        Ok(())
    }

    /// Ends the active call, leaving the closing picture available until the next start.
    pub async fn finish_call(&mut self) -> Result<(), DriverError> {
        if let Some((call, driver)) = &self.call
            && !call.is_ended()
        {
            let result = driver
                .voice_call()
                .expect("the call's driver offers calls")
                .stop_call(call.session)
                .await;
            call.end(End::Stopped)
                .await
                .map_err(DriverError::Internal)?;
            result?;
        }
        Ok(())
    }

    /// Keeps the recording's last words and ends the call before changing sessions.
    pub async fn finish(&mut self, activity: &VoiceActivity) -> Result<(), DriverError> {
        self.finish_recording(activity).await?;
        self.finish_call().await?;
        // Readers of the old session keep their own watch until they see the final picture.
        self.call = None;
        *lock(&activity.recording) = None;
        Ok(())
    }
}
