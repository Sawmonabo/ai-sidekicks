//! Where a driver hands a plan its agent finished, so the plan record is written from the
//! provider's own text, and reports the end of a provider request it held for the plan's verdict.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::plan::{PlanHoldEndedReason, PlanId};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

/// A plan as its provider sent it, never read off the disk.
#[derive(Clone, Debug)]
pub struct ProviderPlan {
    /// The id the driver minted before handing the plan over, which the record is written under.
    pub plan_id: PlanId,
    /// The session.
    pub session_id: SessionId,
    /// The run that proposed it.
    pub run_id: RunId,
    /// The plan's markdown.
    pub text: String,
    /// Where the provider wrote the plan as a file, where it did.
    pub plan_file_path: Option<FilesystemPath>,
    /// Cancellation of the original request waiting on the verdict, if the provider holds one.
    pub request_withdrawn: Option<CancellationToken>,
}

/// Whether the proposal reached the plan record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanIntake {
    /// The record committed. A withdrawal during the write must end the hold.
    Recorded,
    /// The request was withdrawn before the write. The previous plan still stands.
    Withdrawn,
}

/// A held plan request the provider let go before any verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderPlanHoldEnd {
    /// The session.
    pub session_id: SessionId,
    /// The plan whose request was held.
    pub plan_id: PlanId,
    /// Why the hold ended.
    pub reason: PlanHoldEndedReason,
}

/// A destination can start its process before the first message is committed.
pub enum HandOffPlan {
    /// Register for compaction but wait for the provider's own copy before supplying text.
    Pending,
    /// The Markdown for this provider, without the opening instruction or transcript pointer.
    Ready(String),
}

/// The plan record's intake, registered through a `PortRegistration`. A plan that cannot reach
/// it, unregistered or failing to record, records nothing, and a provider request held for it is
/// refused at once.
pub trait PlanPort: Send + Sync {
    /// The held requests shared by all the drivers that hand this record their plans.
    fn requests(&self) -> &Arc<PlanRequests>;

    /// Reads the seed of an active hand-off to this provider. Returns `None` without a
    /// matching hand-off and fails if the seed cannot be read.
    fn read_hand_off_plan(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<Option<HandOffPlan>, Box<dyn Error + Send + Sync>>>;

    /// Records `plan` under its `plan_id` and releases the requests of the plans its record
    /// set aside. Returns `Withdrawn` if the request ended before the write, or an error
    /// if recording failed.
    fn take_plan(
        &self,
        plan: ProviderPlan,
    ) -> BoxFuture<'_, Result<PlanIntake, Box<dyn Error + Send + Sync>>>;

    /// Reopens a waiting plan whose held request ended; one whose request is not held, or that is
    /// settled, stays as it is. An error when the record could not be written.
    fn end_plan_hold(
        &self,
        hold_end: ProviderPlanHoldEnd,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

// A consumed refusal stays empty until its pending request closes.
type Refusals = HashMap<(SessionId, PlanId), Option<BoxFuture<'static, ()>>>;

/// A request stays with its admitting process. Only that process knows how to refuse it when
/// another plan replaces it, even when a different provider proposes the replacement.
#[derive(Default)]
pub struct PlanRequests {
    writes: KeyedLock<SessionId>,
    refusals: Mutex<Refusals>,
}

/// Owned by one pending request. Closing or withdrawing it removes its refusal.
pub struct PlanRegistration {
    requests: Arc<PlanRequests>,
    key: (SessionId, PlanId),
}

impl PlanRequests {
    /// Register before the plan is published. A duplicate returns `None`.
    pub fn register(
        self: &Arc<Self>,
        session_id: SessionId,
        plan_id: PlanId,
        refusal: BoxFuture<'static, ()>,
    ) -> Option<PlanRegistration> {
        let key = (session_id, plan_id);
        let mut refusals = lock(&self.refusals);
        let Entry::Vacant(entry) = refusals.entry(key) else {
            return None;
        };
        entry.insert(Some(refusal));
        Some(PlanRegistration {
            requests: Arc::clone(self),
            key,
        })
    }

    /// Order a proposal against held answers before taking any storage or append locks.
    /// Only the committed write names the requests to release. Take their refusals once
    /// before letting answers through again, then run them outside all the locks.
    /// A write error passes through with the previous requests intact.
    pub async fn record<Failure>(
        &self,
        session_id: SessionId,
        write: impl Future<Output = Result<Vec<PlanId>, Failure>>,
    ) -> Result<PlanIntake, Failure> {
        let released = {
            let _writing = self.writes.acquire(session_id).await;
            let older = write.await?;
            let mut refusals = lock(&self.refusals);
            older
                .into_iter()
                .filter_map(|id| refusals.get_mut(&(session_id, id))?.take())
                .collect::<Vec<_>>()
        };
        for refuse in released {
            refuse.await;
        }
        Ok(PlanIntake::Recorded)
    }
}

impl PlanRegistration {
    /// Keep a replacement from committing during the wire write. None if already superseded.
    pub async fn answer(&self) -> Option<KeyHold<'_, SessionId>> {
        let writing = self.requests.writes.acquire(self.key.0).await;
        lock(&self.requests.refusals)
            .get(&self.key)
            .is_some_and(Option::is_some)
            .then_some(writing)
    }
}

impl Drop for PlanRegistration {
    fn drop(&mut self) {
        lock(&self.requests.refusals).remove(&self.key);
    }
}

/// Mints a new plan's id, which its driver sets on the plan before handing it over.
pub fn mint_plan_id() -> PlanId {
    PlanId::try_from(mint_uuid_v7()).expect("a minted UUIDv7 is a plan id")
}
