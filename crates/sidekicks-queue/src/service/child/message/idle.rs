//! Only the provider that still holds the previous run can supply this
//! continuation. Its new run must own the queued opening before any input.
use std::sync::Arc;

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemId};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::{DriverError, is_session_process_unavailable};
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::message_handing::MessageHanding;
use sidekicks_provider::driver::native_helpers::{
    IdleHelperMessage, IdleHelperReceipt, IdleHelperTarget,
};
use sidekicks_provider::driver::run_control::{HelperAdmission, NativeHelperStart};
use sidekicks_session::agent_tree::controls::ChildRunControlError;
use sidekicks_session::agent_tree::discussion::{Discussion, Participant, resolve_direct_helper};
use sidekicks_session::agent_tree::lookup::read_helper_by_subagent_id;
use sidekicks_session::queue_store::limits::LimitRelease;
use sidekicks_session::queue_store::{NewQueueItem, QueueItemReader, QueueItemRecord};
use sidekicks_session::run::read::{RunStateReader, read_run_provider, read_run_through};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::oneshot;

use super::super::direct_input_unavailable;
use super::{RunQueue, SendKey, discussion_item};
use crate::error::QueueError;
use crate::recorder::SendRoute;
use crate::refusals::queue_item_not_found;

enum Sender {
    Device {
        replaces: Option<QueueItemId>,
        release: Option<LimitRelease>,
    },
    Peer(Box<Discussion>),
}

struct Opening {
    helper: IdleHelperTarget,
    provider: ProviderId,
    sender: Sender,
    item: NewQueueItem,
    cancel: AppendCancellation,
}

impl RunQueue {
    pub(in crate::service::child) async fn steer_idle_helper(
        &self,
        hold: KeyHold<'_, SessionId>,
        item: NewQueueItem,
        key: SendKey,
        replaces: Option<QueueItemId>,
        release: Option<LimitRelease>,
    ) -> Result<QueueItemRecord, QueueError> {
        let session = *hold.key();
        if let Some(id) = replaces {
            self.sends.child_replacement(&item, id, None).await?;
        }
        let (helper, provider) = self.device_target(&item).await?;
        let device = item.device_id.clone();
        let handle = item.child_handle.clone();
        drop(hold);
        let result = self
            .send_idle(Opening {
                helper,
                provider,
                sender: Sender::Device { replaces, release },
                item,
                cancel: self.delivery.shutdown_signal().into(),
            })
            .await;
        // A provider failure after admission still owns this request. Never
        // turn a lost acknowledgment into a second opening.
        if let Some(saved) = key.read_for(&self.pool, session, true).await? {
            if saved.device_id != device || saved.child_handle != handle {
                return Err(queue_item_not_found(saved.id).into());
            }
            return Ok(saved);
        }
        match result {
            Ok(())
            | Err(QueueError::Canceled | QueueError::Driver(DriverError::SteerTurnEnded(_))) => {
                Err(direct_input_unavailable())
            }
            Err(QueueError::Refused(error)) if is_session_process_unavailable(&error) => {
                Err(direct_input_unavailable())
            }
            Err(QueueError::Driver(error)) if is_session_process_unavailable(&error) => {
                Err(direct_input_unavailable())
            }
            Err(QueueError::Driver(DriverError::Refused(error))) => Err((*error).into()),
            Err(error) => Err(error),
        }
    }

    async fn device_target(
        &self,
        item: &NewQueueItem,
    ) -> Result<(IdleHelperTarget, ProviderId), QueueError> {
        let session = item.session_id;
        let run = item.target_run_id;
        let handle = item
            .child_handle
            .clone()
            .ok_or_else(direct_input_unavailable)?;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                resolve_direct_helper(&snapshot, session, bound, &handle, run)
                    .map_err(|error| QueueError::Child(Box::new(ChildRunControlError::Tree(error))))
            })
            .await?
            .ok_or_else(direct_input_unavailable)
    }

    pub(super) async fn message_idle_helper(
        &self,
        target: Discussion,
        key: SendKey,
        content: MessageContent,
        cancel: AppendCancellation,
    ) -> Result<QueueItemId, QueueError> {
        let Participant::Native(helper) = &target.participant else {
            return Err(QueueError::Canceled);
        };
        let item = discussion_item(&target, key.clone(), content);
        let id = item.id;
        let result = self
            .send_idle(Opening {
                helper: helper.clone(),
                provider: target.agent.binding.provider_name.clone(),
                sender: Sender::Peer(Box::new(target.clone())),
                item,
                cancel,
            })
            .await;
        match result {
            Ok(()) => Ok(id),
            Err(error) => self.discussion_receipt(&target, &key).await?.ok_or(error),
        }
    }

    // Once an opening enters its provider the queue must collect its receipt,
    // even when the original requester disconnects before the echo.
    async fn send_idle(&self, opening: Opening) -> Result<(), QueueError> {
        if self.continues.is_closed() {
            return Err(QueueError::Stopped);
        }
        let queue = self.this.upgrade().ok_or(QueueError::Stopped)?;
        let (admitted, committed) = oneshot::channel();
        let device = matches!(opening.sender, Sender::Device { .. });
        let send = self
            .continues
            .spawn(async move { queue.open_idle(opening, admitted).await });
        tokio::select! {
            // Return the committed queue state. Delivery still needs its own
            // receipt. A peer retains its sending authority through the call.
            Ok(()) = committed, if device => Ok(()),
            result = send => result.map_err(|error| QueueError::AgentStart(Box::new(error)))?,
        }
    }

    // A missing independent owner needs its own stored binding and grants.
    // The idle sleep owner alone can wake a sleeping session process.
    async fn wake_helper_owner(
        &self,
        target: &IdleHelperTarget,
        provider: &ProviderId,
        driver: &Arc<dyn ProviderDriver>,
    ) -> Result<Option<Box<dyn Send>>, QueueError> {
        let owner = target.direct_owner.ok_or(QueueError::Canceled)?;
        let session = target.session_id;
        let previous = target.previous;
        let provider = provider.clone();
        let id = target.subagent_id.as_str().to_owned();
        let (child, carrier) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let helper = read_helper_by_subagent_id(&snapshot, session, &provider, &id)?
                    .filter(|child| {
                        child.own_run_id == previous && child.own_run_state.is_terminal()
                    })
                    .ok_or(QueueError::Canceled)?;
                let carrier = read_run_provider(&snapshot, &previous)?
                    .filter(|carrier| carrier.provider == provider)
                    .ok_or(QueueError::Canceled)?;
                Ok::<_, QueueError>((helper, carrier))
            })
            .await?;
        if !driver.can_reopen_helper(&child) {
            return Err(QueueError::Canceled);
        }
        if carrier.independent_owner.is_some() {
            if !driver.needs_helper_resume(owner) {
                return Err(QueueError::Canceled);
            }
            self.reattach_independent(target, driver, carrier).await?;
            Ok(None)
        } else if driver.session_process_state(&session) == SessionProcessState::Down {
            self.awake
                .hold_awake(session)
                .await
                .map(Some)
                .map_err(QueueError::NotAwake)
        } else {
            Err(QueueError::Canceled)
        }
    }

    async fn open_idle(
        self: Arc<Self>,
        opening: Opening,
        admitted: oneshot::Sender<()>,
    ) -> Result<(), QueueError> {
        let session_id = opening.item.session_id;
        let helper = &opening.helper;
        let provider = &opening.provider;
        let driver = self.providers.lookup(provider)?;
        if matches!(opening.sender, Sender::Peer(_))
            && !read_run_through::<QueueError>(&self.pool, helper.parent)
                .await?
                .is_some_and(|parent| {
                    parent.session_id == session_id && parent.state == RunState::Running
                })
        {
            return Err(QueueError::Canceled);
        }
        self.lost_folders
            .refuse_lost_folder(session_id, None)
            .await?;
        if self.admission.reached_limit(session_id).await?.is_some() {
            return Err(QueueError::Canceled);
        }
        let words = opening
            .item
            .body
            .as_message()
            .ok_or(QueueError::Canceled)?
            .provider_words();
        let item_id = opening.item.id;
        let place = self
            .admission
            .reserve_helper(NativeHelperStart {
                session_id,
                parent: Some(helper.parent),
                call_id: item_id.to_string(),
                recipient: Some((provider.clone(), helper.subagent_id.as_str().to_owned())),
                exempt_from_parallel_limit: false,
            })
            .await?;
        QueueError::check_admission(Some(&opening.cancel))?;
        // Select the carrier's live payer only after the admission waits.
        let _awake;
        let send = if let Some(send) = driver.idle_helper(helper.clone()).await {
            send
        } else {
            _awake = self.wake_helper_owner(helper, provider, &driver).await?;
            driver
                .idle_helper(helper.clone())
                .await
                .ok_or(QueueError::Canceled)?
        };
        let queue = Arc::clone(&self);
        let handing = driver.message_handing();
        let result = send(IdleHelperMessage {
            item_id,
            words: words.as_str().to_owned(),
            authority: opening.cancel.clone(),
            shutdown: self.delivery.shutdown_signal(),
            admit: Box::new(move |run| {
                Box::pin(async move {
                    // The helper has entered the tree. Its own run now counts.
                    drop(place);
                    let receipt = queue
                        .claim_helper_opening(opening, run, handing)
                        .await
                        .map_err(driver_error)?;
                    let _sent = admitted.send(());
                    Ok(receipt)
                })
            }),
        })
        .await;
        // Waiting inside the actor would block a prior job using that actor.
        self.delivery.settle(session_id).await;
        result.map_err(|error| {
            let DriverError::Internal(inner) = error else {
                return QueueError::Driver(error);
            };
            match inner.downcast::<QueueError>() {
                Ok(error) => *error,
                Err(error) => QueueError::Driver(DriverError::Internal(error)),
            }
        })
    }

    async fn claim_helper_opening(
        self: Arc<Self>,
        opening: Opening,
        run: RunId,
        handing: MessageHanding,
    ) -> Result<IdleHelperReceipt, QueueError> {
        let Opening {
            mut helper,
            provider,
            sender,
            mut item,
            cancel,
        } = opening;
        let session_id = item.session_id;
        let hold = self.session_lock.hold_checked(session_id).await?;
        QueueError::check_admission(Some(&cancel))?;
        self.refuse_unchangeable(session_id).await?;
        let parent = helper.parent;
        let peer = matches!(sender, Sender::Peer(_));
        // The provider registered a new run. Only its own run ID may have changed.
        if helper.previous == run {
            return Err(QueueError::Canceled);
        }
        item.target_run_id = run;
        helper.previous = run;
        let (replaces, release) = match sender {
            Sender::Device { replaces, release } => {
                if self.device_target(&item).await? != (helper, provider) {
                    return Err(direct_input_unavailable());
                }
                (replaces, release)
            }
            Sender::Peer(mut expected) => {
                expected.participant = Participant::Native(helper);
                expected.run_id = run;
                expected.state = RunState::Running;
                self.check_discussion(&expected).await?;
                (None, None)
            }
        };
        let ready = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let runs = RunStateReader::new(&snapshot);
                Ok::<_, QueueError>(
                    runs.read_run_parentage(&parent)?.is_some_and(|row| {
                        row.session_id == session_id && (!peer || row.state == RunState::Running)
                    }) && runs.read_run_parentage(&run)?.is_some_and(|row| {
                        row.session_id == session_id
                            && row.parent_run_id == Some(parent)
                            && row.reached_by == Some(ChildRunProvenance::ProviderSubagent)
                            && row.state == RunState::Running
                    }) && QueueItemReader::new(&snapshot)
                        .list_waiting_for_run(&run)?
                        .is_empty(),
                )
            })
            .await?;
        if !ready || self.admission.reached_limit(session_id).await?.is_some() {
            return Err(QueueError::Canceled);
        }
        let id = item.id;
        let saved = self
            .sends
            .send_child(
                &hold,
                item,
                replaces,
                SendRoute::IdleHelper,
                release,
                Some(cancel),
            )
            .await?;
        if saved.id != id {
            return Err(QueueError::Canceled);
        }
        self.delivery
            .claim_idle_opening(&saved, run, handing)
            .ok_or(QueueError::Stopped)
    }
}

fn driver_error(error: QueueError) -> DriverError {
    if let QueueError::Refused(refusal) = error {
        refusal.into()
    } else {
        DriverError::Internal(Box::new(error))
    }
}
