//! Every control runs one undo at a time per session. The key returns a saved result or
//! resumes a recorded conversation cut. A fresh undo checks consent before stopping work,
//! captures files, applies the requested legs, and releases the session on every exit.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::control::RunRecoveryUndo;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreOutcome, SessionRestoreRequest, SessionRestoreResend,
    SessionRestoreScope, SessionRestoreStops, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_session::checkpoints::restore_cuts::{FilesPutBack, RecordedCut};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::interventions::service::{InterventionError, InterventionService};
use sidekicks_session::queue_store::CurrentLeadRun;
use sidekicks_session::run::engine::undo::RollbackCompanions;
use sidekicks_std::keyed_lock::KeyedLock;
use tokio::time::timeout;

use super::{ConversationCut, ConversationCutError, ProviderCut};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::service::RunQueue;
use crate::undo::{SESSION_START, UndoStopError, UndoStopSet, UndoStops};

mod outcome;
mod restore;
mod steps;
mod unsend;

use self::outcome::{failed_after_stops, reason_of, recorded_files_answer, restore_outcome};
use self::steps::recorded_cut;

/// How long an undo waits out a pause or a resume of the session's lead already under way.
pub const UNDO_PAUSE_WAIT_BOUND: Duration = Duration::from_secs(60);

/// A reviewed recovery belongs to its original run. Only a still-open question can
/// supply a settlement and authorize a new cut.
pub struct RecoveryUndo {
    /// The run that asked this question.
    pub run_id: RunId,
    /// The exact preview, file choice and any restart agreement.
    pub consent: RunRecoveryUndo,
    /// Absent on replay of an already settled question.
    pub settlement: Option<RollbackCompanions>,
}

/// The files leg of an undo, which the caller that puts files back supplies for the one undo, each
/// call handed the checkpoint the files go back to: the reach's, or on a retry the one its key
/// recorded with the cut.
trait UndoFiles: Send + Sync {
    /// Takes the after-captures of the commands stopped after `checkpoint`, once everything after
    /// it has stopped and the lead's turn has ended. Each command's window closes once, so a
    /// retry's call never replaces a capture an earlier attempt took. Fails with the reason the
    /// files stay as they are.
    fn capture_after<'a>(
        &'a self,
        checkpoint: &'a Checkpoint,
    ) -> BoxFuture<'a, Result<(), SessionRestoreFailure>>;

    /// Puts the files back to `checkpoint`; a second call finishes what an earlier one left.
    fn put_back<'a>(&'a self, checkpoint: &'a Checkpoint) -> BoxFuture<'a, FilesPutBack>;
}

/// What an undo puts back, with the files leg wherever the files are in it.
#[derive(Clone, Copy)]
enum UndoScope<'files> {
    /// The conversation and the files together.
    ConversationAndFiles(&'files dyn UndoFiles),
    /// The conversation alone.
    Conversation,
    /// The files alone.
    Files(&'files dyn UndoFiles),
}

impl<'files> UndoScope<'files> {
    /// The scope as the wire names it.
    fn requested(&self) -> SessionRestoreScope {
        match self {
            Self::ConversationAndFiles(_) => SessionRestoreScope::ConversationAndFiles,
            Self::Conversation => SessionRestoreScope::Conversation,
            Self::Files(_) => SessionRestoreScope::Files,
        }
    }

    // The files leg, where the files are in scope.
    fn files(&self) -> Option<&'files dyn UndoFiles> {
        match self {
            Self::ConversationAndFiles(files) | Self::Files(files) => Some(*files),
            Self::Conversation => None,
        }
    }
}

/// Why an undo moved nothing and reports nothing, each a failure before anything was stopped: the
/// session's hold is let go before this answers.
#[derive(Debug, thiserror::Error)]
pub enum UndoError {
    /// A cloud checkpoint has no conversation or message to resend.
    #[error("Undoing a bring-back can only restore files")]
    BringBackScope,
    /// A files-only undo cannot take over a conversation cut awaiting completion.
    #[error("This request belongs to an unfinished conversation restore")]
    PendingCut,
    /// The preview could not read its files or coverage.
    #[error(transparent)]
    Files(Box<sidekicks_session::checkpoints::put_back::PutBackError>),
    /// The restore task ended without an answer.
    #[error("Interrupted by a restart")]
    Interrupted(#[from] tokio::task::JoinError),
    /// The saved result or its session could not be read, or completion could not be written.
    #[error(transparent)]
    Record(#[from] QueueError),
    /// The point names no checkpoint of the session, or a message cursor naming no place, or its
    /// message was not sent through the queue.
    #[error(transparent)]
    Point(Box<ConversationCutError>),
    /// A later undo cut the conversation back past the point (`session.checkpoint.superseded`).
    #[error("the undo's point lies in history a later undo cut away")]
    Superseded,
    /// The session's lead run could not be read.
    #[error("the session's lead run could not be read")]
    Lead(#[source] Box<QueueError>),
    /// A pause or resume of the lead under way did not end within [`UNDO_PAUSE_WAIT_BOUND`].
    #[error("the pause of run {run_id} did not settle in time for the undo")]
    PauseNotSettled {
        /// The lead run.
        run_id: RunId,
    },
    /// Whether the undo's key already cut the conversation could not be read.
    #[error("whether the undo already cut the conversation could not be read")]
    RecordedCut(#[source] Box<QueueError>),
    /// Whether the provider's conversation already ends at the point could not be read.
    #[error(transparent)]
    ProviderRead(Box<ConversationCutError>),
    /// The session's process could not be opened.
    #[error(transparent)]
    Session(Box<ProviderSessionError>),
    /// What started after the point could not be read.
    #[error(transparent)]
    Stops(Box<UndoStopError>),
}

impl UndoError {
    /// The refusal that identifies this failure to a caller.
    pub fn refusal_code(&self) -> RefusalCode {
        match self {
            Self::Record(error) => outcome::queue_refusal(error),
            Self::Lead(error) | Self::RecordedCut(error) => outcome::queue_refusal(error),
            Self::Point(error) | Self::ProviderRead(error) => outcome::cut_refusal(error),
            Self::Superseded => RefusalCode::SessionCheckpointSuperseded,
            Self::BringBackScope
            | Self::PendingCut
            | Self::Files(_)
            | Self::Interrupted(_)
            | Self::Session(_)
            | Self::PauseNotSettled { .. }
            | Self::Stops(_) => RefusalCode::SessionRestoreFailed,
        }
    }
}

/// Why an undo that already stopped something moved nothing more, which it reports as its outcome.
#[derive(Debug, thiserror::Error)]
enum UndoStepFailure {
    /// What started after the point was not all stopped.
    #[error(transparent)]
    Stops(UndoStopError),
    /// The cut turns' held calls were not settled.
    #[error(transparent)]
    HeldCalls(ProviderSessionError),
    /// The undo's interrupt did not end the lead's turn.
    #[error("the undo's interrupt did not end the lead's turn")]
    Interrupt(#[source] InterventionError),
    /// The edited message could not be kept before the cut.
    #[error("the undo's edited message could not be kept")]
    Stage(#[source] QueueError),
    /// A later undo cut the conversation back past the point while this one stopped its work.
    #[error("the undo's point lies in history a later undo cut away")]
    Superseded,
    /// A lead turn started after the undo's recorded cut, so its retry leaves the files as they
    /// are.
    #[error("a turn started after the undo's cut, so its files were not all put back")]
    TurnSinceCut,
}

/// Runs every undo in its one order, over the run queue, the interventions and the undo's stops.
pub struct UndoService {
    queue: Arc<RunQueue>,
    interventions: Arc<InterventionService>,
    stops: UndoStops,
    // One undo of a session at a time, so a second one reads its point and its key after the first.
    undos: KeyedLock<SessionId>,
}

// A conversation the undo's key recorded cut, with the resend its record keeps.
struct RecordedConversation {
    draft: Vec<SessionRestoreResend>,
    resend: Option<SessionRestoreResend>,
}

// What the undo's steps after the stops take.
struct HeldAfterStops<'files, Reach> {
    session_id: SessionId,
    scope: UndoScope<'files>,
    undo_key: ClientUuid,
    companions: RollbackCompanions,
    point: UndoPoint<Reach>,
    conversation: Option<ConversationLeg<Reach>>,
    live_turn: Option<RunId>,
    restart: Option<SessionRestoreStops>,
}

// Where an undo goes back to, as its steps read it once.
struct UndoPoint<Reach> {
    // The checkpoint the cut's reach stands at, which the files go back to.
    checkpoint: Checkpoint,
    // Messages the key recorded with the cut before the put-back.
    draft: Vec<SessionRestoreResend>,
    // What a resend of the edited message sends, built over what the undo takes back.
    resend: Option<SessionRestoreResend>,
    // The person's edit of the pressed message, which the cut composes its resend from again.
    edited: Option<SessionRestoreResend>,
    // What the provider's read and the cut take, `None` for the checkpoint a recorded cut kept.
    reach: Option<Reach>,
}

impl<Reach> UndoPoint<Reach> {
    // The sequence of the event the undo goes back to; what started after it is stopped.
    fn after_sequence(&self) -> i64 {
        self.checkpoint.stop_sequence()
    }
}

// What an undo does to the conversation.
enum ConversationLeg<Reach> {
    // The cut of `reach` is asked of the provider, or recorded as one the provider already made.
    Cut {
        provider_cut: ProviderCut,
        reach: Reach,
    },
    // The undo's key recorded its cut, so the conversation is answered as applied.
    Recorded,
}

// The steps an undo runs, in the order `run_undo` gives them.
trait UndoSteps: Sync {
    // The session's hold for the undo.
    type Hold: Send + Sync;
    // What the point's read gives the provider's read and the cut.
    type Reach: Send + Sync;

    fn read_outcome(
        &self,
        identity: RestoreIdentity,
    ) -> BoxFuture<'_, Result<Option<SessionRestoreOutcome>, QueueError>>;

    fn finish<'a>(
        &'a self,
        identity: RestoreIdentity,
        target: SessionRestoreTarget,
        sequence: i64,
        outcome: &'a mut SessionRestoreOutcome,
    ) -> BoxFuture<'a, Result<(), QueueError>>;

    fn may_restart(reach: &Self::Reach) -> bool;

    fn agree_to_restart(hold: &mut Self::Hold);

    fn hold(&self, session_id: SessionId, undo_key: ClientUuid) -> BoxFuture<'_, Self::Hold>;

    fn read_recorded_cut(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<Option<RecordedCut>, QueueError>>;

    fn read_point(
        &self,
        session_id: SessionId,
        target: SessionRestoreTarget,
        scope: SessionRestoreScope,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'_, Result<UndoPoint<Self::Reach>, ConversationCutError>>;

    fn read_lead(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<CurrentLeadRun>, QueueError>>;

    fn wait_out_pause(&self, run_id: RunId) -> BoxFuture<'_, ()>;

    fn is_live(&self, session_id: SessionId) -> bool;

    fn read_stops(
        &self,
        session_id: SessionId,
        after_sequence: i64,
    ) -> BoxFuture<'_, Result<UndoStopSet, UndoStopError>>;

    fn close_unrecorded_fork(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>>;

    fn make_live(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>>;

    fn read_provider_cut<'a>(
        &'a self,
        session_id: SessionId,
        reach: &'a Self::Reach,
    ) -> BoxFuture<'a, Result<ProviderCut, ConversationCutError>>;

    fn stop(
        &self,
        session_id: SessionId,
        after_sequence: i64,
        consented: SessionRestoreStops,
    ) -> BoxFuture<'_, Result<(), UndoStopError>>;

    fn settle_held_calls(
        &self,
        session_id: SessionId,
        after_sequence: i64,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>>;

    fn interrupt(
        &self,
        run_id: RunId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), InterventionError>>;

    fn stage_resend(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
        resend: SessionRestoreResend,
    ) -> BoxFuture<'_, Result<(), QueueError>>;

    fn cut<'a>(
        &'a self,
        hold: &'a Self::Hold,
        reach: &'a Self::Reach,
        companions: RollbackCompanions,
        provider_cut: ProviderCut,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'a, Result<ConversationCut, ConversationCutError>>;

    fn record_files(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
        files: FilesPutBack,
    ) -> BoxFuture<'_, Result<(), QueueError>>;

    fn release(
        &self,
        hold: Self::Hold,
        resend: Option<SessionRestoreResend>,
        device_id: DeviceId,
    ) -> BoxFuture<'_, Result<(), QueueError>>;

    fn unstage_resend(
        &self,
        session_id: SessionId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), QueueError>>;
}

// What the held part of an undo came to: its report, and the resend its release sends.
struct HeldUndo {
    outcome: SessionRestoreOutcome,
    resend: Option<SessionRestoreResend>,
}

impl UndoService {
    /// The service over `queue`, interrupting the lead through `interventions` and stopping what
    /// started after the point through `stops`.
    pub fn new(
        queue: Arc<RunQueue>,
        interventions: Arc<InterventionService>,
        stops: UndoStops,
    ) -> Self {
        Self {
            queue,
            interventions,
            stops,
            undos: KeyedLock::new(),
        }
    }
}

// Check the complete request under the session lock, before a hold can release or reorder
// a resend. Retrying an interrupted cut uses the original checkpoint and the same consent.
async fn run_undo<Steps: UndoSteps>(
    steps: &Steps,
    undos: &KeyedLock<SessionId>,
    request: &SessionRestoreRequest,
    device_id: DeviceId,
    files: &dyn UndoFiles,
    recovery: Option<RecoveryUndo>,
) -> Result<SessionRestoreOutcome, UndoError> {
    let session_id = request.session_id;
    let _one_undo = undos.acquire(session_id).await;
    let files_only = request.scope == SessionRestoreScope::Files;
    if matches!(request.target, SessionRestoreTarget::BringBack { .. })
        && (!files_only || request.resend.is_some())
    {
        return Err(UndoError::BringBackScope);
    }
    let consent = recovery
        .as_ref()
        .map(|answer| (answer.run_id, &answer.consent));
    let identity = RestoreIdentity::new(request, &device_id, consent);
    let undo_key = identity.key.clone();
    if let Some(saved) = steps.read_outcome(identity.clone()).await? {
        return Ok(saved);
    }
    // Refuse before the hold, whose release can send or unstage a kept message.
    if files_only && recorded_cut(steps, session_id, &undo_key).await?.is_some() {
        return Err(UndoError::PendingCut);
    }
    let scope = match request.scope {
        SessionRestoreScope::ConversationAndFiles => UndoScope::ConversationAndFiles(files),
        SessionRestoreScope::Conversation => UndoScope::Conversation,
        SessionRestoreScope::Files => UndoScope::Files(files),
    };
    // Only a committed conversation cut takes this statement. StopsChanged and
    // RestartRequired leave the person free to accept a new preview.
    let mut companions = match recovery {
        Some(answer) => answer.settlement,
        None => Some(RollbackCompanions::default()),
    };
    if let Some(settlement) = &mut companions {
        settlement.write.statements.push(identity.record(None));
    }
    let is_resend_kept = request.resend.is_some();
    let mut hold = steps.hold(session_id, undo_key.clone()).await;
    let mut selected = None;
    let held = run_held(steps, &mut hold, request, scope, companions, &mut selected).await;
    let resend = match &held {
        Ok(held) => held.resend.clone(),
        Err(_) => None,
    };
    let is_resent = resend.is_some();
    let released = steps.release(hold, resend, device_id).await;
    if is_resend_kept && let Err(error) = steps.unstage_resend(session_id, undo_key.clone()).await {
        // A kept resend left behind goes back into the draft at the next start.
        tracing::error!(
            session_id = %session_id,
            error = &error as &(dyn std::error::Error + 'static),
            "the undo's kept edited message was not dropped"
        );
    }
    let outcome = held?.outcome;
    let mut outcome = match released {
        Ok(()) => outcome,
        Err(error) if is_resent => SessionRestoreOutcome::ResendUnapplied {
            code: outcome::queue_refusal(&error),
            reason: reason_of(&error),
        },
        Err(error) => {
            // The hold is let go whatever the release answers; what failed is the opening of the
            // lead's next turn, which the session's next send opens.
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "opening the lead's next turn after an undo failed"
            );
            outcome
        }
    };
    if matches!(
        outcome,
        SessionRestoreOutcome::RestoreFinished { .. }
            | SessionRestoreOutcome::ResendUnapplied { .. }
    ) {
        steps
            .finish(
                identity,
                request.target.clone(),
                selected.expect("a completed restore read its point"),
                &mut outcome,
            )
            .await?;
    }
    Ok(outcome)
}

fn live_turn(lead: Option<&CurrentLeadRun>) -> Option<RunId> {
    lead.filter(|lead| {
        matches!(
            lead.state,
            RunState::Starting
                | RunState::Running
                | RunState::WaitingForApproval
                | RunState::WaitingForInput
        )
    })
    .map(|lead| lead.run_id)
}

// The undo's steps under its `hold`, up to the release.
async fn run_held<Steps: UndoSteps>(
    steps: &Steps,
    hold: &mut Steps::Hold,
    request: &SessionRestoreRequest,
    scope: UndoScope<'_>,
    companions: Option<RollbackCompanions>,
    selected: &mut Option<i64>,
) -> Result<HeldUndo, UndoError> {
    let session_id = request.session_id;
    let undo_key = request.client_idempotency_key.clone();
    let requested = request.scope;
    let has_conversation = requested != SessionRestoreScope::Files;
    // A recorded cut removed the original point. Resume from the checkpoint the key kept.
    let recorded = if has_conversation {
        recorded_cut(steps, session_id, &undo_key).await?
    } else {
        None
    };
    if let Some(cut) = &recorded {
        *selected = Some(cut.checkpoint.stop_sequence());
    }
    // A recorded cut's resend goes under the undo's key, so a retry after it sends it once.
    let mut point = match recorded {
        Some(recorded) => match scope
            .files()
            .map(|_| recorded_files_answer(recorded.files, recorded.is_lead_turn_started_since))
        {
            Some(None) => UndoPoint {
                checkpoint: recorded.checkpoint,
                draft: recorded.draft,
                resend: recorded.resend,
                edited: None,
                reach: None,
            },
            answered => {
                return Ok(HeldUndo {
                    outcome: restore_outcome(
                        requested,
                        Some(Ok(recorded.draft)),
                        answered.flatten(),
                    ),
                    resend: recorded.resend,
                });
            }
        },
        None if companions.is_none() => return Err(UndoError::Superseded),
        None => steps
            .read_point(
                session_id,
                request.target.clone(),
                requested,
                request.resend.clone(),
            )
            .await
            .map_err(|error| {
                if matches!(error, ConversationCutError::Superseded) {
                    UndoError::Superseded
                } else {
                    UndoError::Point(Box::new(error))
                }
            })?,
    };
    let after_sequence = point.after_sequence();
    *selected = Some(after_sequence);
    let read_lead = || async move {
        steps
            .read_lead(session_id)
            .await
            .map_err(|error| UndoError::Lead(Box::new(error)))
    };
    // A pause or a resume still in its driver call is waited out before the lead's state is read.
    let mut lead = read_lead().await?;
    if let Some(run_id) = lead.as_ref().map(|lead| lead.run_id) {
        if timeout(UNDO_PAUSE_WAIT_BOUND, steps.wait_out_pause(run_id))
            .await
            .is_err()
        {
            return Err(UndoError::PauseNotSettled { run_id });
        }
        lead = read_lead().await?;
    }
    // A paused, queued, interrupted or ended lead has no turn to end.
    let live_turn = live_turn(lead.as_ref());
    // Checked before anything moves; a restore of the files alone also ends the lead's live turn,
    // which the person agreed to with the rest.
    let consented = &request.stops;
    let restart =
        (has_conversation && request.restart_agreed == Some(true)).then(|| consented.clone());
    {
        let set = steps
            .read_stops(
                session_id,
                if restart.is_some() {
                    SESSION_START
                } else {
                    after_sequence
                },
            )
            .await
            .map_err(|error| UndoError::Stops(Box::new(error)))?;
        let mut stops = set.named_stops();
        stops.lead_run_id = live_turn.filter(|_| !has_conversation);
        if set.has_grown_past(consented)
            || stops
                .lead_run_id
                .is_some_and(|run_id| consented.lead_run_id != Some(run_id))
        {
            return Ok(HeldUndo {
                outcome: SessionRestoreOutcome::StopsChanged { stops },
                resend: None,
            });
        }
    }
    // A fork an earlier cut left running unrecorded goes first, so nothing reaches it and the
    // provider is asked of the conversation the cut was made from.
    if has_conversation {
        steps
            .close_unrecorded_fork(session_id)
            .await
            .map_err(|error| UndoError::Session(Box::new(error)))?;
    }
    // The cut and the held calls' settle reach the provider through the session's live process.
    if has_conversation && lead.is_some() && !steps.is_live(session_id) {
        steps
            .make_live(session_id, point.checkpoint.run_id)
            .await
            .map_err(|error| UndoError::Session(Box::new(error)))?;
    }
    // A missing message or conversation file refuses the undo before any work stops.
    let conversation = match (has_conversation, point.reach.take()) {
        (false, _) => None,
        (true, None) => Some(ConversationLeg::Recorded),
        (true, Some(reach)) => Some(ConversationLeg::Cut {
            provider_cut: steps
                .read_provider_cut(session_id, &reach)
                .await
                .map_err(|error| UndoError::ProviderRead(Box::new(error)))?,
            reach,
        }),
    };
    let is_cut_recorded = matches!(conversation, Some(ConversationLeg::Recorded));
    match steps
        .stop(session_id, after_sequence, consented.clone())
        .await
    {
        Ok(()) => {}
        Err(UndoStopError::Grew { mut stops }) => {
            stops.lead_run_id = live_turn.filter(|_| !has_conversation);
            return Ok(HeldUndo {
                outcome: SessionRestoreOutcome::StopsChanged { stops },
                resend: None,
            });
        }
        Err(UndoStopError::Refused(error)) if error.code == RefusalCode::SessionChangeRefused => {
            return Err(QueueError::from(error).into());
        }
        // Each failed before a stop was sent; one after them is marked `AfterStops`.
        Err(
            error @ (UndoStopError::Pool(_)
            | UndoStopError::Database(_)
            | UndoStopError::Log(_)
            | UndoStopError::ToolCalls(_)
            | UndoStopError::Agents(_)
            | UndoStopError::PointNotFound { .. }),
        ) => return Err(UndoError::Stops(Box::new(error))),
        Err(
            error @ (UndoStopError::Sweep(_)
            | UndoStopError::AfterStops(_)
            | UndoStopError::Refused(_)
            | UndoStopError::NotStopped { .. }
            | UndoStopError::StillRunning { .. }),
        ) => {
            return Ok(failed_after_stops(
                scope,
                &UndoStepFailure::Stops(error),
                is_cut_recorded.then_some(RecordedConversation {
                    draft: point.draft,
                    resend: point.resend,
                }),
            ));
        }
    }
    // From here a failure reports, since something may already have stopped.
    held_after_stops(
        steps,
        hold,
        HeldAfterStops {
            session_id,
            scope,
            undo_key,
            companions: companions.unwrap_or_default(),
            point,
            conversation,
            live_turn,
            restart,
        },
    )
    .await
}

// The undo's steps once its stops have run: a step that fails is the undo's outcome, nothing
// restored with its cause.
async fn held_after_stops<Steps: UndoSteps>(
    steps: &Steps,
    hold: &mut Steps::Hold,
    held: HeldAfterStops<'_, Steps::Reach>,
) -> Result<HeldUndo, UndoError> {
    let HeldAfterStops {
        session_id,
        scope,
        undo_key,
        companions,
        point,
        conversation: leg,
        live_turn,
        restart,
    } = held;
    let requested = scope.requested();
    let after_sequence = point.after_sequence();
    // A conversation the key recorded cut stays applied whatever fails, with its resend sent.
    let recorded_resend = || {
        matches!(leg, Some(ConversationLeg::Recorded)).then(|| RecordedConversation {
            draft: point.draft.clone(),
            resend: point.resend.clone(),
        })
    };
    if steps.is_live(session_id)
        && let Err(error) = steps.settle_held_calls(session_id, after_sequence).await
    {
        return Ok(failed_after_stops(
            scope,
            &UndoStepFailure::HeldCalls(error),
            recorded_resend(),
        ));
    }
    if let Some(run_id) = live_turn
        && let Err(error) = steps.interrupt(run_id, undo_key.clone()).await
    {
        return Ok(failed_after_stops(
            scope,
            &UndoStepFailure::Interrupt(error),
            recorded_resend(),
        ));
    }
    let captured = match scope.files() {
        Some(files) => Some((files, files.capture_after(&point.checkpoint).await)),
        None => None,
    };
    let mut conversation = None;
    let mut resend = None;
    match leg {
        None => {}
        Some(ConversationLeg::Recorded) => {
            conversation = Some(Ok(point.draft));
            resend = point.resend.clone();
        }
        Some(ConversationLeg::Cut {
            provider_cut,
            reach,
        }) => {
            // Recheck after the waits. Only the driver's actual in-place refusal can offer a
            // restart, even when compaction was known before the cut.
            if provider_cut != ProviderCut::AlreadyMade && Steps::may_restart(&reach) {
                let all = steps
                    .read_stops(session_id, SESSION_START)
                    .await
                    .map_err(|error| UndoError::Stops(Box::new(error)))?;
                if let Some(consented) = restart {
                    if all.has_grown_past(&consented) {
                        return Ok(HeldUndo {
                            outcome: SessionRestoreOutcome::StopsChanged {
                                stops: all.named_stops(),
                            },
                            resend: None,
                        });
                    }
                    Steps::agree_to_restart(hold);
                } else if all == UndoStopSet::default() {
                    Steps::agree_to_restart(hold);
                }
            }
            if let Some(kept) = &point.resend
                && let Err(error) = steps
                    .stage_resend(session_id, undo_key.clone(), kept.clone())
                    .await
            {
                return Ok(failed_after_stops(
                    scope,
                    &UndoStepFailure::Stage(error),
                    None,
                ));
            }
            let cut = steps
                .cut(hold, &reach, companions, provider_cut, point.edited.clone())
                .await;
            conversation = Some(match cut {
                Ok(ConversationCut::Applied {
                    resend: cut_resend,
                    reach,
                    ..
                }) => {
                    resend = cut_resend;
                    Ok(reach.draft())
                }
                Ok(ConversationCut::RestartRequired) => {
                    let set = steps
                        .read_stops(session_id, SESSION_START)
                        .await
                        .map_err(|error| UndoError::Stops(Box::new(error)))?;
                    return Ok(HeldUndo {
                        outcome: SessionRestoreOutcome::RestartRequired {
                            interrupted: provider_cut != ProviderCut::BeforeCompaction,
                            stops: set.named_stops(),
                        },
                        resend: None,
                    });
                }
                Err(
                    error @ (ConversationCutError::MessageMissing(_)
                    | ConversationCutError::FileGone(_)),
                ) => {
                    return Err(UndoError::ProviderRead(Box::new(error)));
                }
                Ok(ConversationCut::Degraded { fallback_action }) => Err(SessionRestoreFailure {
                    code: RefusalCode::SessionRestoreFailed,
                    reason: fallback_action
                        .and_then(NonEmptyText::new)
                        .unwrap_or_else(|| {
                            NonEmptyText::new(
                                "the provider took a fallback instead of cutting the \
                                         conversation"
                                    .to_owned(),
                            )
                            .expect("a fixed reason has words")
                        }),
                }),
                Err(ConversationCutError::Superseded) => {
                    return Ok(failed_after_stops(
                        scope,
                        &UndoStepFailure::Superseded,
                        None,
                    ));
                }
                Err(error) => Err(SessionRestoreFailure {
                    code: outcome::cut_refusal(&error),
                    reason: reason_of(&error),
                }),
            });
        }
    }
    let put_back = match captured {
        Some((files, Ok(()))) => Some(files.put_back(&point.checkpoint).await),
        Some((_, Err(failure))) => Some(FilesPutBack::Failed(failure)),
        None => None,
    };
    // Beside the key's recorded cut, so a retry answers files all put back and puts back nothing,
    // and answers what a put-back left once a turn has started since.
    if matches!(conversation, Some(Ok(_)))
        && let Some(files) = &put_back
        && let Err(error) = steps
            .record_files(session_id, undo_key, files.clone())
            .await
    {
        // A retry under the key then puts the files back again.
        tracing::error!(
            session_id = %session_id,
            error = &error as &(dyn std::error::Error + 'static),
            "the undo's files were put back, but its key's record of that was not written"
        );
    }
    Ok(HeldUndo {
        outcome: restore_outcome(requested, conversation, put_back),
        resend,
    })
}

#[cfg(test)]
mod tests;
