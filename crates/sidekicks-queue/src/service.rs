//! The run queue: a person's sends to a session's lead, the reviews of a session's changes queued
//! as its next item, the messages the daemon sends for a plan's verdict and their withdrawal once
//! what they carry out has ended, and the edit, removal and reorder of the messages still waiting.
//! A send is written whole before anything acts on it. Every decision on a session's waiting
//! messages is taken under the queue's one lock per session, so a send, a change and a run's end
//! never interleave; a skill pick is resolved before the lock, so a read waiting at the memory gate
//! never holds the session's writes. A change to a message a provider was handed takes it back
//! first, and one the provider does not give back reads not delivered and leaves the change. A send
//! into a paused or pausing run resumes it once the lock is let go, or once a hold on the session's
//! lead lets go. An undo holds the session's lead while it cuts the conversation, and its release
//! sends the edited message ahead of every send held meanwhile; a compaction holds it while the
//! provider compacts, asked at rest or held on the lead's queue behind a running turn.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCreateRequest, AgentQueueItemCreateResponse, PlanMessage, QueueItemId,
    QueueItemState, SessionMention,
};
use sidekicks_contracts::session::controls::methods::SessionCodeReviewStartRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::ports::{
    ContinueGivenBackListener, LeadFreeRunner, ProcessGoneListener,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::PermissionCheck;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::process_identity::ProviderProcessIds;
use sidekicks_session::changes::refuse_unchangeable_session;
use sidekicks_session::checkpoints::resends::bind_resend_statement;
use sidekicks_session::interventions::store::read_sessions_with_unreleased_interrupts;
use sidekicks_session::queue_store::plan_message::PlanPrompt;
use sidekicks_session::queue_store::{
    QueueItemReader, QueueItemRecord, QueueMessageBody, RecordedQueueItemState,
};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::pause::RunPauseControl;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::lost_folder::LostFolderCheck;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::answer_continue::HaltedRunRecord;
use self::compaction::{CompactionsAtRest, HoldSessionAwake};
use self::lead_hold::QueueLeadFreeRunner;
use self::receipts::{MessageSource, SendKey, SendRequest};
use crate::admission::compactions::QueuedCompactions;
use crate::admission::refused_turn_cut::RefusedTurnCuts;
use crate::admission::{QUEUE_DELIVERY_TIMEOUT, QueueAdmission, QueueAdmissionDeps, RunOpenings};
use crate::changes::QueueChangeSignals;
use crate::delivery::{
    HeldLeadContinuation, InterruptedRunContinuation, OpeningMessages, QueueDelivery,
    QueueDeliveryDeps,
};
use crate::error::QueueError;
use crate::memory_gate::MemoryGate;
use crate::provider_session::ProviderSessions;
use crate::provider_session::held_run_continue::ContinueGivenBack;
use crate::recorder::{QueueRecorder, QueueRecorderDeps};
use crate::run_lifecycle::hand_back::refused_runs::{read_refused_runs, read_refused_session_ids};
use crate::run_lifecycle::{QueueRunLifecycle, QueueRunLifecycleDeps, RunLifecycleListener};
use crate::run_token_limit::RunTokenLimitReader;
use crate::send::{QueueSendItem, QueueSendMessage, QueueSends, QueueSendsDeps, SendTarget};
use crate::session_lock::{QueueSessionLock, UnreleasedInterrupts};

pub use crate::recorder::PlanVerdictWrite;

mod agent_picks;
pub mod answer_continue;
mod cancel;
mod child;
pub use child::{AgentRunStart, BridgeMessage, BridgeRecipient};
pub mod compaction;
mod interrupt;
mod lead_hold;
mod limits;
mod list;
pub(crate) mod receipts;
mod reorder;
pub mod undo;
pub mod withdrawal;

/// The statements the run queue's reads prepare that no other reading service's set holds: a queue
/// item by id, by id within one public queue, by a send's idempotency key and by the plan it
/// carries out, a session's live and current lead runs and waiting targets, its latest helper run,
/// a run's public messages and its bridge task, the sessions with a message waiting for a run
/// that ended or has not started, a session's interrupts whose release
/// left their choice unsettled and the sessions holding one, the trigger of a run's newest
/// interrupted end, the queue stream's reads of the changes after a cursor and of the waiting
/// items from the first place and after a place, the parent, opening and terminal of a workflow
/// step's agent run, and an undo's reads: a checkpoint by its message
/// and by its snapshot, and a session's lead runs after one. Its other reads (a session's queue,
/// the messages waiting for a run, a run's row, its provider, its agent and account, a session's
/// state, its lead and its step bound, a binding by its id, the events at a sequence, a run's
/// rollbacks, a session's live runs with their open turns and its ended runs holding an open
/// turn, whether a newer lead run took a run's turn) are in the idle sleep's, the run engine's,
/// the run pause's, the binding store's, the snapshot list's, the session service's, the provider
/// sessions' and the restart settle's sets.
pub const RUN_QUEUE_STATEMENT_CAPACITY: usize = 23;

/// What the run queue reads, writes and calls.
pub struct RunQueueDeps {
    /// The read pool every queue and run read goes through.
    pub pool: Arc<DatabaseReadPool>,
    /// The event log every queue event is appended to.
    pub event_log: Arc<EventLogService>,
    /// The writer a change no event records goes through.
    pub writer: Arc<DatabaseWriter>,
    /// The queues' change signals.
    pub signals: Arc<QueueChangeSignals>,
    /// Starts, continues and ends runs.
    pub engine: Arc<RunEngine>,
    /// The drivers and their descriptors.
    pub providers: Arc<ProviderRegistry>,
    /// Opens each session's provider session.
    pub provider_sessions: Arc<ProviderSessions>,
    /// The gate every start waits its turn at.
    pub memory_gate: Arc<MemoryGate>,
    /// The identity of each session's provider process.
    pub processes: Arc<dyn ProviderProcessIds>,
    /// Resumes a paused run a send went into, and settles what resumes kept.
    pub pauses: Arc<RunPauseControl>,
    /// The committed events the run lifecycle follows.
    pub followers: Arc<SessionEventFollowers>,
    /// Where each damaged session's log stops being readable.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// Reads each provider's current account, which a new run follows when its session is bound
    /// to none.
    pub provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Reads the token limit a new lead run is admitted with.
    pub token_limits: Arc<PortRegistration<Arc<dyn RunTokenLimitReader>>>,
    /// Marks a run whose continue after an orphaned answer failed on the daemon's side as halted.
    pub halted_runs: Arc<dyn HaltedRunRecord>,
    /// Binds a kept message's files to their stored copies, for the words a continued helper's
    /// messages make in its lead's continue, reads what a message of files alone carries, and
    /// reads the files of the messages a list or a reorder answers.
    pub attachments: Arc<dyn AttachmentResolver>,
    /// Holds a session's provider process up through a compaction.
    pub awake: Arc<dyn HoldSessionAwake>,
    /// Refuses a person's message to a session whose working folder is lost.
    pub lost_folders: Arc<LostFolderCheck>,
}

/// The daemon's one run queue: the handlers' sends and changes, the interventions' interrupts, and
/// the run lifecycle that follows every committed run state change.
pub struct RunQueue {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    pauses: Arc<RunPauseControl>,
    engine: Arc<RunEngine>,
    // The drivers, whose conversation cut an undo asks for.
    providers: Arc<ProviderRegistry>,
    // The provider sessions, whose binding cursors an undo's cut is fenced on, and which a held
    // compaction opens before it is asked.
    provider_sessions: Arc<ProviderSessions>,
    // Where each damaged session's log stops being readable, which an undo's read of its message
    // keeps to.
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    recorder: Arc<QueueRecorder>,
    delivery: QueueDelivery,
    admission: Arc<QueueAdmission>,
    memory_gate: Arc<MemoryGate>,
    lifecycle: Arc<QueueRunLifecycle>,
    sends: QueueSends,
    session_lock: Arc<QueueSessionLock>,
    // The queue itself, for the releases it settles on tasks of their own.
    this: Weak<RunQueue>,
    // The releases settling once the session's hold is free.
    releases: TaskTracker,
    // One lock covers a live Undo, its status read and either kind of recovery.
    undos: KeyedLock<SessionId>,
    interrupted_undo: Notify,
    // A limit release prepares its target outside the session lock. The next lock must
    // not start another dispatch while this one prepares or reacquires it.
    continuing_limits: KeyedLock<(RunId, i64)>,
    // Holds a lead hold's release before it resumes the paused run it opened.
    #[cfg(test)]
    resume_pause: sidekicks_std::pause_point::PausePoint,
    // Continues after an answer and plan sends that must finish even if their callers leave.
    continues: TaskTracker,
    // Where a continue that failed on the daemon's side halts its run.
    halted_runs: Arc<dyn HaltedRunRecord>,
    // Holds a session's process up through a compaction.
    awake: Arc<dyn HoldSessionAwake>,
    // Reads the files of the messages a list or a reorder answers.
    attachments: Arc<dyn AttachmentResolver>,
    // The compactions asked at rest still running, by session and key.
    compactions_at_rest: CompactionsAtRest,
    // Refuses a send to a session whose working folder is lost.
    lost_folders: Arc<LostFolderCheck>,
    _following: FollowerAttachment,
}

impl RunQueue {
    /// The queue over `deps`, following every session's committed events from now on.
    pub fn new(deps: RunQueueDeps) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Self>| {
            let RunQueueDeps {
                pool,
                event_log,
                writer,
                signals,
                engine,
                providers,
                provider_sessions,
                memory_gate,
                processes,
                pauses,
                followers,
                read_damaged_from_sequence,
                provider_accounts,
                token_limits,
                halted_runs,
                attachments,
                awake,
                lost_folders,
            } = deps;
            let recorder = Arc::new(QueueRecorder::new(QueueRecorderDeps {
                event_log,
                writer: Arc::clone(&writer),
                signals: Arc::clone(&signals),
            }));
            let session_lock = Arc::new(QueueSessionLock::new());
            let openings = Arc::new(RunOpenings::default());
            let send_attachments = Arc::clone(&attachments);
            let list_attachments = Arc::clone(&attachments);
            let undo_reads = (
                Arc::clone(&providers),
                Arc::clone(&provider_sessions),
                Arc::clone(&read_damaged_from_sequence),
            );
            let mut parts = None;
            let lifecycle = Arc::new_cyclic(|lifecycle: &Weak<QueueRunLifecycle>| {
                let delivery = QueueDelivery::new(QueueDeliveryDeps {
                    pool: Arc::clone(&pool),
                    recorder: Arc::clone(&recorder),
                    providers: Arc::clone(&providers),
                    session_lock: Arc::clone(&session_lock),
                    processes: Arc::clone(&processes),
                    openings: Arc::clone(&openings) as Arc<dyn OpeningMessages>,
                    continuation: Arc::new(lifecycle.clone())
                        as Arc<dyn InterruptedRunContinuation>,
                    held_lead_continuation: Arc::new(this.clone()) as Arc<dyn HeldLeadContinuation>,
                    provider_sessions: Arc::downgrade(&provider_sessions),
                    attachments,
                });
                let admission = Arc::new(QueueAdmission::new(QueueAdmissionDeps {
                    pool: Arc::clone(&pool),
                    recorder: Arc::clone(&recorder),
                    engine: Arc::clone(&engine),
                    provider_sessions: Arc::clone(&provider_sessions),
                    providers: Arc::clone(&providers),
                    provider_accounts,
                    token_limits,
                    memory_gate: Arc::clone(&memory_gate),
                    processes,
                    session_lock: Arc::clone(&session_lock),
                    read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                    openings,
                    delivery: delivery.clone(),
                    compactions: Arc::new(this.clone()) as Arc<dyn QueuedCompactions>,
                    refused_turn_cuts: Arc::new(this.clone()) as Arc<dyn RefusedTurnCuts>,
                    signals,
                    delivery_timeout: QUEUE_DELIVERY_TIMEOUT,
                }));
                parts = Some((delivery.clone(), Arc::clone(&admission)));
                QueueRunLifecycle::new(QueueRunLifecycleDeps {
                    pool: Arc::clone(&pool),
                    recorder: Arc::clone(&recorder),
                    admission,
                    delivery,
                    provider_sessions: Arc::clone(&provider_sessions),
                    memory_gate: Arc::clone(&memory_gate),
                    pauses: Arc::clone(&pauses),
                    session_lock: Arc::clone(&session_lock),
                    engine: Arc::clone(&engine),
                    read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                })
            });
            let (delivery, admission) =
                parts.expect("the lifecycle's construction built its parts");
            let sends = QueueSends::new(QueueSendsDeps {
                pool: Arc::clone(&pool),
                recorder: Arc::clone(&recorder),
                delivery: delivery.clone(),
                admission: Arc::clone(&admission),
                lifecycle: Arc::clone(&lifecycle),
                attachments: send_attachments,
            });
            let following = {
                let lifecycle = Arc::clone(&lifecycle);
                let queue = this.clone();
                followers.follow_all(move |event| {
                    let envelope = &event.envelope;
                    if envelope.event_type() == SessionEventType::SessionClosed
                        && let Some(queue) = queue.upgrade()
                    {
                        queue.compactions_at_rest.forget(envelope.session_id());
                    }
                    lifecycle.observe(event)
                })
            };
            let (providers, provider_sessions, read_damaged_from_sequence) = undo_reads;
            let unreleased: Weak<dyn UnreleasedInterrupts> = this.clone();
            session_lock.settle_with(unreleased);
            Self {
                pool,
                writer,
                pauses,
                engine,
                providers,
                releases: provider_sessions.continues.writes.clone(),
                undos: KeyedLock::new(),
                interrupted_undo: Notify::new(),
                provider_sessions,
                read_damaged_from_sequence,
                recorder,
                delivery,
                admission,
                memory_gate,
                lifecycle,
                sends,
                session_lock,
                this: this.clone(),
                continuing_limits: KeyedLock::new(),
                #[cfg(test)]
                resume_pause: sidekicks_std::pause_point::PausePoint::default(),
                continues: TaskTracker::new(),
                halted_runs,
                awake,
                attachments: list_attachments,
                compactions_at_rest: CompactionsAtRest::default(),
                lost_folders,
                _following: following,
            }
        })
    }

    /// The queue's delivery, which the drivers' ports tell of each message a provider took,
    /// refused or gave back, and which holds the messages waiting for paused runs.
    pub fn delivery(&self) -> QueueDelivery {
        self.delivery.clone()
    }

    /// Registers the listener for hand-off seed settlements. A second registration fails.
    pub fn on_seed_settled(
        &self,
        notify: impl Fn(SessionId, QueueItemId) + Send + Sync + 'static,
    ) -> Result<(), PortRegistrationError> {
        self.recorder.seed_settled.register(Box::new(notify))
    }

    /// The single gate shared by provider starts and workflow steps.
    pub fn memory_gate(&self) -> Arc<MemoryGate> {
        Arc::clone(&self.memory_gate)
    }

    /// The queue's admission, which opens the binding of a turn the daemon starts.
    pub fn admission(&self) -> Arc<QueueAdmission> {
        Arc::clone(&self.admission)
    }

    /// The listener a driver tells of a session's provider process that ended, which moves on
    /// what the process kept for runs that ended; it holds the queue's run lifecycle weakly.
    pub fn process_gone_listener(&self) -> Arc<dyn ProcessGoneListener> {
        Arc::new(RunLifecycleListener(Arc::downgrade(&self.lifecycle)))
    }

    /// The runner a driver writes through outside every hold on a session's lead; it holds the
    /// queue weakly.
    pub fn lead_free_runner(&self) -> Arc<dyn LeadFreeRunner> {
        Arc::new(QueueLeadFreeRunner(self.this.clone()))
    }

    /// The queue settles a late receipt under the original hand after relaunch.
    pub fn continue_given_back_listener(&self) -> Arc<dyn ContinueGivenBackListener> {
        self.provider_sessions
            .continues
            .listener
            .get_or_init(|| {
                Arc::new(ContinueGivenBack {
                    queue: self.this.clone(),
                    releases: self.releases.clone(),
                })
            })
            .clone()
    }

    /// Checks all mentioned sessions in one read before admission or any delivery.
    pub async fn check_mentions(&self, mentions: &[SessionMention]) -> Result<(), QueueError> {
        if mentions.is_empty() {
            return Ok(());
        }
        let ids = mentions
            .iter()
            .map(|mention| mention.session_id)
            .collect::<Vec<_>>();
        self.pool
            .read(ReadLength::Short, move |reader| {
                for id in ids {
                    if !sidekicks_session::directory::lookups::session_exists(reader, &id)? {
                        return Err(QueueError::from(session_not_found(&id)));
                    }
                }
                Ok(())
            })
            .await
    }

    /// Sends one message from `device_id` to the lead of `session_id`, and answers it
    /// as saved; a send again under the same key answers what the first send saved.
    /// `replaces_queue_item_id` edits a waiting message, or sends an item not delivered again, a
    /// review as the same review. A session whose provider process its driver stopped restarting
    /// after a crash loop has it started again first, through the restart `session.restart` takes.
    /// Refuses a session the daemon does not hold, one whose provider has no account to run on
    /// (`provider.account.notRegistered`), one whose provider's process ended again as that start
    /// brought it up (`provider.process.ended`), a start failing otherwise answering as itself, one
    /// closed (`session.alreadyClosed`) or being purged (`session.changeRefused`), one whose
    /// working folder is lost (`session.workingFolder.missing`,
    /// `session.workingFolder.identityMismatch`, `session.worktree.branchGone`), an edit of a
    /// message the agent has taken or its provider did not give back, an edit of a waiting review,
    /// a retry of a message in other words, a review's retry carrying files, skills, an answered
    /// question or a speed, a skill pick the provider does not list or whose read waited past the
    /// delivery timeout, a send the store cannot keep and one whose lead run kept moving under it,
    /// writing nothing. A send into a paused run while an undo or a compaction holds the session's
    /// lead leaves the run's resume to the release.
    pub async fn create(
        &self,
        request: AgentQueueItemCreateRequest,
        device_id: DeviceId,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        self.create_message(request, device_id, None).await
    }

    async fn create_message(
        &self,
        mut request: AgentQueueItemCreateRequest,
        device_id: DeviceId,
        staged_edit: Option<&sidekicks_contracts::session::restore::SessionRestoreResend>,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let session_id = request.session_id;
        let source = if staged_edit.is_some() {
            MessageSource::Undo
        } else {
            MessageSource::Person
        };
        let key = SendKey::message(&request, &device_id, source);
        if let Some(edit) = staged_edit {
            self.writer
                .write(vec![bind_resend_statement(
                    session_id,
                    &key.id,
                    edit,
                    &device_id,
                    key.digest.as_ref().expect("a message has a request digest"),
                )])
                .await?;
        }
        let read = if matches!(source, MessageSource::Undo)
            || request.replaces_queue_item_id.is_some()
            || request.retry_turn.is_some()
        {
            WriterRead::Current
        } else {
            WriterRead::Launch
        };
        // A repeated send answers what the first one saved, whatever its account or limit is now.
        if let Some(saved) = key.read(&self.pool, session_id).await? {
            return Ok(created_response_of(saved));
        }
        self.check_mentions(&request.mentions).await?;
        self.check_session_state(session_id).await?;
        self.lost_folders
            .refuse_lost_folder(session_id, request.workspace_id)
            .await?;
        self.provider_sessions
            .require_writer(session_id, read)
            .await?;
        let (provider, provider_account_id, driver) =
            self.admission.admit_new_work(session_id).await?;
        let run_config = self.admission.lead_run_config(session_id).await?;
        self.check_agent_picks(&request, &provider, source).await?;
        let skills = self
            .admission
            .resolve_skill_picks(
                session_id,
                &provider,
                provider_account_id.clone(),
                driver.as_ref(),
                request.skills.clone(),
                &mut request.content,
            )
            .await?;
        let (written, is_lead_held) = {
            let hold = self.session_lock.hold_checked(session_id).await?;
            if let Some(saved) = key.read(&self.pool, session_id).await? {
                return Ok(created_response_of(saved));
            }
            if request.first_send.is_some() && request.replaces_queue_item_id.is_some() {
                return Err(PermissionCheck::expired().into());
            }
            if let Some(turn) = request.retry_turn {
                self.require_failed_turn(&request, &provider, turn).await?;
            }
            let undo = staged_edit.map(|_| key.clone());
            let message = QueueSendMessage {
                item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
                provider_account_id,
                run_config,
                body: QueueMessageBody {
                    followup: None,
                    bridge_task: None,
                    agent_message: None,
                    content: request.content,
                    mentions: request.mentions,
                    file_mentions: request.file_mentions,
                    agent_picks: request.agents,
                    attachments: request.attachments,
                    skills,
                    skill_picks: request.skills,
                    answers_question_id: request.answers_question_id,
                    output_speed_for_turn: request.output_speed_for_turn,
                    workspace_id: request.workspace_id,
                },
                client_idempotency_key: key,
            };
            let written = match request.replaces_queue_item_id {
                None => {
                    let item = QueueSendItem::person(message, device_id);
                    let target = request
                        .first_send
                        .map(SendTarget::First)
                        .or_else(|| request.retry_turn.map(SendTarget::Turn))
                        .or_else(|| staged_edit.map(|_| SendTarget::Undo));
                    match self.sends.send(&hold, item, target).await {
                        Ok(written) => written,
                        Err(error) => {
                            // Following the run can fail after the edit was admitted.
                            if let Some(undo) = undo
                                && let Some(saved) = undo.read(&self.pool, session_id).await?
                            {
                                tracing::error!(%session_id,
                                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                                    "the lead could not follow its admitted undo edit"
                                );
                                return Ok(created_response_of(saved));
                            }
                            return Err(error);
                        }
                    }
                }
                Some(replaces) => {
                    self.sends
                        .replace(&hold, replaces, message, device_id)
                        .await?
                }
            };
            // Read under the lock, which a lead hold and its release both take, so a resume owed
            // here goes either now or at the release, once; a hold dropped off the runtime lets
            // go without the lock and opens nothing, so its owed resume waits for the next send.
            (written, self.delivery.is_lead_held(session_id))
        };
        if let Some((run_id, run)) = written.resumes
            && !is_lead_held
        {
            self.resume_paused_run(run_id, run.version, None).await;
        }
        Ok(created_response_of(written.item))
    }

    /// Queues the provider's own review of the session's changes as its lead's next item, which
    /// opens a run of its own: behind the live lead run's turn or the messages waiting to continue
    /// the interrupted one, else at once, waking a session with no live process as a message does;
    /// its report lands as the agent's reply. A start again under the same key answers the review
    /// the first queued. Refuses a session the daemon does not hold or whose provider has no driver
    /// or no account to run on (`provider.account.notRegistered`), one closed
    /// (`session.alreadyClosed`) or being purged (`session.changeRefused`), a review the store
    /// cannot keep and one whose lead run kept moving under it, writing nothing.
    pub async fn queue_review(
        &self,
        request: SessionCodeReviewStartRequest,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let SessionCodeReviewStartRequest {
            session_id,
            client_idempotency_key: key,
            target,
        } = request;
        let key = SendKey::new(key, SendRequest::Review(target));
        // A repeated start answers what the first one saved, whatever its account or limit is now.
        if let Some(saved) = key.read(&self.pool, session_id).await? {
            return Ok(created_response_of(saved));
        }
        self.refuse_unchangeable(session_id).await?;
        let (_, provider_account_id, _) = self.admission.admit_new_work(session_id).await?;
        let run_config = self.admission.lead_run_config(session_id).await?;
        let hold = self.session_lock.hold_checked(session_id).await?;
        if let Some(saved) = key.read(&self.pool, session_id).await? {
            return Ok(created_response_of(saved));
        }
        let item = QueueSendItem::Review {
            item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
            target,
            client_idempotency_key: key,
            provider_account_id,
            run_config,
        };
        let written = self.sends.send(&hold, item, None).await?;
        Ok(created_response_of(written.item))
    }

    /// Queues a plan message and commits its verdict in the same write. The plan id for a
    /// build or the hand-off key for a seed identifies the original item on retry.
    pub async fn send_plan_message(
        &self,
        session_id: SessionId,
        plan_message: PlanMessage,
        text: PlanPrompt,
        client_idempotency_key: ClientUuid,
        device_id: DeviceId,
        verdict: PlanVerdictWrite,
    ) -> Result<AgentQueueItemCreateResponse, QueueError> {
        let key = SendKey::new(
            client_idempotency_key,
            SendRequest::Plan(&plan_message, &device_id),
        );
        // A repeated send answers what the first one saved, whatever its account or limit is now.
        if let Some(saved) = key.read(&self.pool, session_id).await? {
            return saved_plan_message(saved, &plan_message);
        }
        self.refuse_unchangeable(session_id).await?;
        let (_, provider_account_id, _) = self.admission.admit_new_work(session_id).await?;
        let run_config = self.admission.lead_run_config(session_id).await?;
        // A hand-off timeout can cancel a wait for the lock. Once writing starts, the queue
        // must still start the run even if the caller leaves during the commit.
        let queue = self.this.upgrade().expect("the queue lives during a call");
        let canceled = CancellationToken::new();
        let _guard = canceled.clone().drop_guard();
        let sending = self.continues.spawn(async move {
            let Some(hold) = queue
                .session_lock
                .hold_before_commit(session_id, &canceled.clone().into())
                .await
            else {
                return Err(QueueError::Stopped);
            };
            let hold = hold?;
            if let Some(saved) = key.read(&queue.pool, session_id).await? {
                return saved_plan_message(saved, &plan_message);
            }
            let item = QueueSendItem::PlanMessage {
                verdict: Some(Box::new(verdict)),
                item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
                plan_message: plan_message.clone(),
                text,
                device_id,
                client_idempotency_key: key,
                provider_account_id,
                run_config,
            };
            let written = queue
                .sends
                .send(&hold, item, Some(SendTarget::Plan(canceled)))
                .await?;
            saved_plan_message(written.item, &plan_message)
        });
        match sending.await {
            Ok(result) => result,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Refuse desktop work on a closed, purged or externally owned conversation.
    /// Fails on a session or binding read error.
    pub async fn refuse_unchangeable(&self, session_id: SessionId) -> Result<(), QueueError> {
        self.check_session_state(session_id).await?;
        self.admission.require_writer(session_id).await
    }

    async fn check_session_state(&self, session_id: SessionId) -> Result<(), QueueError> {
        if let Some(state) =
            read_session_state_through::<QueueError>(&self.pool, session_id).await?
        {
            refuse_unchangeable_session(&session_id, state)?;
        }
        Ok(())
    }

    /// Reads every session's waiting messages again from the record, once the daemon has started
    /// and its recovery has settled the runs it found live: an interrupt's release left unsettled
    /// before the restart is settled again, a run the messages wait for that ended before the
    /// restart is ended as at its end, and a queued run is started. Return any edit interrupted
    /// before its cut. A committed restore owns its edit through completion. The messages
    /// of a turn too long for the context window that a failed
    /// run's end did not hand back since its session's last completed lead turn are handed back
    /// before the messages are read. Answers each session whose settle, return, hand-back or read
    /// failed, with why, every session tried; fails as the read of the sessions fails.
    pub async fn recover(&self) -> Result<Vec<(SessionId, QueueError)>, QueueError> {
        let read_damaged = Arc::clone(&self.read_damaged_from_sequence);
        let (unreleased, waiting, refused) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let refused: Vec<_> = read_refused_session_ids(reader, &*read_damaged)?
                    .into_iter()
                    .map(|session_id| {
                        (
                            session_id,
                            read_refused_runs(reader, &*read_damaged, session_id),
                        )
                    })
                    .collect();
                Ok::<_, QueueError>((
                    read_sessions_with_unreleased_interrupts(reader)?,
                    QueueItemReader::new(reader).list_sessions_with_unstarted_waiting()?,
                    refused,
                ))
            })
            .await?;
        // A pre-cut reservation owns only the draft. Its return cannot
        // suppress reconciliation of unrelated messages already waiting.
        let interrupted = self.return_interrupted_edits().await?;
        let mut failures = Vec::new();
        for session_id in unreleased {
            let (_hold, settled) = self.session_lock.hold_settled(session_id).await;
            if let Err(error) = settled {
                failures.push((session_id, error));
            }
        }
        for (session_id, refused_runs) in refused {
            if failures.iter().any(|(failed, _)| *failed == session_id) {
                continue;
            }
            let refused_runs = match refused_runs {
                Ok(refused_runs) => refused_runs,
                Err(error) => {
                    failures.push((session_id, error.into()));
                    continue;
                }
            };
            for refused_run in refused_runs {
                let hold = match self.session_lock.hold_checked(session_id).await {
                    Ok(hold) => hold,
                    Err(error) => {
                        failures.push((session_id, error));
                        break;
                    }
                };
                if let Err(error) = self.lifecycle.hand_back(&hold, refused_run.run_id).await {
                    failures.push((session_id, error));
                }
            }
        }
        let reconciles: Vec<_> = waiting
            .into_iter()
            .filter(|session_id| !failures.iter().any(|(failed, _)| failed == session_id))
            .map(|session_id| (session_id, self.lifecycle.reconcile(session_id)))
            .collect();
        for (session_id, reconciled) in reconciles {
            match reconciled.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push((session_id, error)),
                Err(_dropped) => failures.push((session_id, QueueError::DrainEnded)),
            }
        }
        failures.extend(interrupted);
        Ok(failures)
    }

    /// Waits until no continue, start, drain, release or hand of the queue runs, so a hand in
    /// flight finishes or fails before it answers. Work keeps being taken meanwhile: each kind of
    /// work is waited for in turn, again until all five are idle at once, since a continue may
    /// drain, a drain may start a run, a run's end a release and either a hand.
    pub async fn stop(&self) {
        self.continues.close();
        self.lifecycle.close();
        self.admission.close();
        self.releases.close();
        self.delivery.close();
        // A continue may drain, a drain may start a run, a run's end a release, and either a hand:
        // each tracker is waited in that order until none holds work.
        loop {
            self.continues.wait().await;
            self.lifecycle.wait().await;
            self.admission.wait().await;
            self.releases.wait().await;
            self.delivery.wait().await;
            if self.continues.is_empty()
                && self.lifecycle.is_idle()
                && self.admission.is_idle()
                && self.releases.is_empty()
                && self.delivery.close_receipts_if_idle()
            {
                return;
            }
        }
    }

    async fn read_queue(
        &self,
        session_id: SessionId,
        child_handle: Option<ChildHandle>,
        state: Option<QueueItemState>,
    ) -> Result<Vec<QueueItemRecord>, QueueError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).list(
                    &session_id,
                    child_handle.as_ref(),
                    state,
                )?)
            })
            .await
    }
}

// A client key is visible to the caller. An unrelated send under it cannot settle a plan.
fn saved_plan_message(
    saved: QueueItemRecord,
    expected: &PlanMessage,
) -> Result<AgentQueueItemCreateResponse, QueueError> {
    if matches!(
        &saved.body,
        sidekicks_session::queue_store::QueueItemBody::PlanMessage { plan_message, .. }
            if plan_message == expected
    ) {
        return Ok(created_response_of(saved));
    }
    Err(sidekicks_ipc::domain_error::DomainError::new(
        "The key belongs to another message.",
        sidekicks_contracts::jsonrpc::refusal::RefusalCode::AgentQueueItemPersistenceUnavailable,
    )
    .into())
}

// The answer to a send: the item as saved, with the reason of one never delivered or handed back.
fn created_response_of(item: QueueItemRecord) -> AgentQueueItemCreateResponse {
    let queue_item_id = item.id;
    let created_at = item.created_at;
    match item.state {
        RecordedQueueItemState::Queued => AgentQueueItemCreateResponse::Queued {
            queue_item_id,
            created_at,
            not_delivered_reason: None,
            handed_back_reason: None,
        },
        RecordedQueueItemState::Admitted => AgentQueueItemCreateResponse::Admitted {
            queue_item_id,
            created_at,
            not_delivered_reason: None,
            handed_back_reason: None,
        },
        RecordedQueueItemState::Superseded => AgentQueueItemCreateResponse::Superseded {
            queue_item_id,
            created_at,
            not_delivered_reason: None,
            handed_back_reason: None,
        },
        RecordedQueueItemState::Canceled => AgentQueueItemCreateResponse::Canceled {
            queue_item_id,
            created_at,
            not_delivered_reason: None,
            handed_back_reason: None,
        },
        RecordedQueueItemState::NotDelivered { reason } => {
            AgentQueueItemCreateResponse::NotDelivered {
                queue_item_id,
                created_at,
                not_delivered_reason: reason,
                handed_back_reason: None,
            }
        }
        RecordedQueueItemState::HandedBack { reason } => AgentQueueItemCreateResponse::HandedBack {
            queue_item_id,
            created_at,
            not_delivered_reason: None,
            handed_back_reason: reason,
        },
    }
}

#[cfg(test)]
mod tests;
