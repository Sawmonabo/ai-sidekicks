//! Wait on committed projection changes only while the pane has a read open.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use sidekicks_artifact::plans::store::StoredPlanHolds;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::directory::{
    RemoteControlState, SessionOverviewRead, SessionOverviewReadRequest,
    SessionOverviewReadResponse, SessionOverviewRemoteControl,
};
use sidekicks_contracts::transcript::run_facts::RunStateEventType;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::directory::list_feed::{SessionListFeed, SessionListReadError};
use sidekicks_session::directory::overview::SessionOverviewQuery;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Instant, sleep_until};

/// An unchanged read returns after this much time.
pub(super) const HOLD: Duration = Duration::from_secs(10);

/// HTTP and local IPC share one revision. Only the digest survives between reads.
pub(super) struct Overview {
    reads: Arc<DatabaseReadPool>,
    list: Arc<SessionListFeed>,
    followers: Arc<SessionEventFollowers>,
    query: Arc<SessionOverviewQuery>,
    revision: Mutex<(Option<blake3::Hash>, u64)>,
}

impl Overview {
    /// Installs the held read on the main local socket too.
    pub(super) fn register(
        registry: &mut MethodRegistryBuilder,
        reads: Arc<DatabaseReadPool>,
        list: Arc<SessionListFeed>,
        followers: Arc<SessionEventFollowers>,
    ) -> Result<Arc<Self>, RegistrationError> {
        let overview = Arc::new(Self {
            reads,
            list,
            followers,
            query: Arc::new(SessionOverviewQuery::new(&StoredPlanHolds)),
            revision: Mutex::new((None, 0)),
        });
        let ipc = Arc::clone(&overview);
        registry.register::<SessionOverviewRead, _>(
            move |request: SessionOverviewReadRequest, _: HandlerContext| {
                let ipc = Arc::clone(&ipc);
                async move { ipc.read(request).await }.boxed()
            },
        )?;
        Ok(overview)
    }

    /// Attaches before reading, so no write can fall between the snapshot and the wait.
    pub(super) async fn read(
        &self,
        request: SessionOverviewReadRequest,
    ) -> Result<SessionOverviewReadResponse, HandlerError> {
        let deadline = Instant::now() + HOLD;
        let mut refreshes = self.list.refreshes();
        let wake = Arc::new(Notify::new());
        let changed = Arc::clone(&wake);
        let _attachment = self.followers.follow_all(move |event| {
            let kind = event.envelope.event_type();
            if RunStateEventType::try_from(kind).is_ok()
                || matches!(
                    kind,
                    SessionEventType::SessionCreated
                        | SessionEventType::SessionRenamed
                        | SessionEventType::SessionRestoreCompleted
                        | SessionEventType::AgentProviderBindingChanged
                        | SessionEventType::UserMessageSent
                        | SessionEventType::PlanProposed
                        | SessionEventType::PlanAccepted
                        | SessionEventType::PlanKept
                        | SessionEventType::PlanHandedOff
                        | SessionEventType::PlanHoldEnded
                )
            {
                changed.notify_one();
            }
            Ok(())
        });
        loop {
            let snapshot = self.snapshot().await?;
            if snapshot.revision != request.after_revision || Instant::now() >= deadline {
                return Ok(snapshot);
            }
            tokio::select! {
                () = sleep_until(deadline) => return Ok(snapshot),
                () = wake.notified() => {}
                result = refreshes.changed() => {
                    result.expect("this read holds the list feed open");
                }
            }
        }
    }

    async fn snapshot(&self) -> Result<SessionOverviewReadResponse, HandlerError> {
        // Serialize the snapshot and its mark so two readers cannot publish in reverse order.
        let mut revision = self.revision.lock().await;
        let query = Arc::clone(&self.query);
        let (sessions, digest) = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let sessions = query.read(reader)?;
                let mut digest = blake3::Hasher::new();
                serde_json::to_writer(&mut digest, &sessions)
                    .expect("the projection writes to an infallible hash writer");
                Ok::<_, SessionListReadError>((sessions, digest.finalize()))
            })
            .await?;
        if revision.0 != Some(digest) {
            revision.0 = Some(digest);
            revision.1 += 1;
        }
        Ok(SessionOverviewReadResponse {
            sessions,
            revision: SafeInt::new(revision.1).expect("a process cannot serve 2^53 revisions"),
            remote_control: SessionOverviewRemoteControl {
                state: RemoteControlState::Off,
            },
        })
    }
}
