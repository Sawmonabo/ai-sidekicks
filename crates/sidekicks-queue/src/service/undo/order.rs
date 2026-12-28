//! Every control runs one undo at a time per session. The key returns a saved result or
//! resumes a recorded conversation cut. A fresh undo checks consent before stopping work,
//! captures files, applies the requested legs, and releases the session on every exit.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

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
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_session::checkpoints::put_back::PutBackError;
use sidekicks_session::checkpoints::restore_cuts::FilesPutBack;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::{AcceptedRestore, RestoreIdentity};
use sidekicks_session::interventions::service::{InterventionError, InterventionService};
use sidekicks_session::queue_store::CurrentLeadRun;
use sidekicks_session::run::engine::undo::RollbackCompanions;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::retry::waits::RETRY_WAITS;
use tokio::time::{sleep, timeout};

use super::{ConversationCut, ConversationCutError, ProviderCut};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::service::RunQueue;
use crate::undo::{SESSION_START, UndoStopError, UndoStopSet, UndoStops};

pub mod helper;
mod outcome;
mod recovery;
mod restore;
mod steps;
mod unsend;

use self::outcome::{failed_after_stops, reason_of, recorded_files_answer, restore_outcome};
use self::restore::UndoFiles;
use self::steps::{UndoSteps, recorded_cut};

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
    /// Only a freshly reviewed helper can authorize a native thread cut.
    pub helper: Option<Box<helper::HelperRestore>>,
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

/// A failed request or an interrupted restore whose final result is still unknown.
/// The session's hold is let go before this answers.
#[derive(Debug, thiserror::Error)]
pub enum UndoError {
    /// The native provider refused this helper's exact boundary.
    #[error("{0}")]
    HelperUnavailable(&'static str),
    /// A cloud checkpoint has no conversation or message to resend.
    #[error("Undoing a bring-back can only restore files")]
    BringBackScope,
    /// A files-only undo cannot take over a conversation cut awaiting completion.
    #[error("This request belongs to an unfinished conversation restore")]
    PendingCut,
    /// A different undo still owns this session's checkpoint files.
    #[error("An earlier undo in this session hasn’t finished")]
    EarlierUndo,
    /// The accepted plan remains authoritative until its completion can be saved.
    #[error("Undo was interrupted before its result could be confirmed")]
    Unfinished(#[source] Box<QueueError>),
    /// The preview could not read its files or coverage.
    #[error(transparent)]
    Files(Box<PutBackError>),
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
            Self::HelperUnavailable(_)
            | Self::BringBackScope
            | Self::PendingCut
            | Self::EarlierUndo
            | Self::Unfinished(_)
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
    /// A later undo cut the conversation back past the point while this one stopped its work.
    #[error("the undo's point lies in history a later undo cut away")]
    Superseded,
    /// Another action superseded the original authorization.
    #[error("The session changed before Undo could finish restoring these files.")]
    SessionChanged,
}

/// Runs every undo in its one order, over the run queue, the interventions and the undo's stops.
pub struct UndoService {
    queue: Arc<RunQueue>,
    interventions: Arc<InterventionService>,
    stops: UndoStops,
}

// Only a live control can authorize new stops and a provider cut. A saved
// request can only settle work already committed under its own identity.
enum UndoSource<'a> {
    Control(Option<&'a mut RecoveryUndo>),
    Interrupted(&'a AcceptedRestore),
}

// What the undo's steps after the stops take.
struct HeldAfterStops<'files, Reach> {
    session_id: SessionId,
    scope: UndoScope<'files>,
    identity: &'files RestoreIdentity,
    companions: RollbackCompanions,
    point: UndoPoint<Reach>,
    provider_cut: Option<ProviderCut>,
    live_turn: Option<RunId>,
    restart: Option<SessionRestoreStops>,
}

// Where an undo goes back to, as its steps read it once.
struct UndoPoint<Reach> {
    // The checkpoint the cut's reach stands at, which the files go back to.
    checkpoint: Checkpoint,
    // What a resend of the edited message sends, built over what the undo takes back.
    resend: Option<SessionRestoreResend>,
    // The person's edit of the pressed message, which the cut composes its resend from again.
    edited: Option<SessionRestoreResend>,
    // The same provider reach for preview and cut.
    reach: Reach,
}

impl<Reach> UndoPoint<Reach> {
    // The sequence of the event the undo goes back to; what started after it is stopped.
    fn after_sequence(&self) -> i64 {
        self.checkpoint.stop_sequence()
    }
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
    source: UndoSource<'_>,
) -> Result<SessionRestoreOutcome, UndoError> {
    let session_id = request.session_id;
    let _one_undo = undos.acquire(session_id).await;
    let files_only = request.scope == SessionRestoreScope::Files;
    if matches!(request.target, SessionRestoreTarget::BringBack { .. })
        && (!files_only || request.resend.is_some())
    {
        return Err(UndoError::BringBackScope);
    }
    let answering_question = matches!(source, UndoSource::Control(Some(_)));
    let interrupted = matches!(source, UndoSource::Interrupted(_));
    let (identity, mut companions) = match source {
        UndoSource::Control(recovery) => {
            let consent = recovery
                .as_ref()
                .map(|answer| (answer.run_id, &answer.consent));
            let identity = RestoreIdentity::new(request, &device_id, consent);
            let settlement = match recovery {
                Some(answer) => answer.settlement.take(),
                None => Some(RollbackCompanions::default()),
            };
            (identity, settlement)
        }
        UndoSource::Interrupted(grant) => (grant.identity(), None),
    };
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
    if let Some(settlement) = &mut companions {
        settlement.write.statements.push(identity.record(None));
    }
    let mut hold = steps.hold(session_id, undo_key.clone()).await;
    let mut progress = RestoreProgress {
        identity: &identity,
        selected: None,
        committed: interrupted,
        staged: false,
    };
    let mut held = run_held(steps, &mut hold, request, scope, companions, &mut progress).await;
    // Reconcile an unconfirmed publication once, from the last durable progress.
    // No new stops, cut, selection, or retry of a settled file failure.
    if progress.committed
        && matches!(&held, Err(UndoError::Record(error)) if publication_unconfirmed(error))
    {
        sleep(RETRY_WAITS[0]).await;
        held = run_held(steps, &mut hold, request, scope, None, &mut progress).await;
    }
    let resend = match &held {
        Ok(held) => held.resend.clone(),
        Err(_) => None,
    };
    let is_resent = resend.is_some();
    let released = steps.release(hold, resend, device_id).await;
    // If a write failed, distinguish a committed cut from a preview or
    // provider-only rewind. Only a committed cut still owns the staged edit.
    if progress.staged {
        let keep = match &held {
            Ok(held) => matches!(held.outcome, SessionRestoreOutcome::RestoreFinished { .. }),
            Err(_) if progress.committed => true,
            Err(
                UndoError::Record(_)
                | UndoError::RecordedCut(_)
                | UndoError::PendingCut
                | UndoError::ProviderRead(_),
            ) => recorded_cut(steps, session_id, &undo_key).await?.is_some(),
            Err(_) => false,
        };
        if !keep {
            steps
                .unstage_resend(session_id, undo_key)
                .await
                .map_err(|error| UndoError::Unfinished(Box::new(error)))?;
        }
    }
    let selected = progress.selected;
    let outcome = match held {
        Ok(held) => held.outcome,
        Err(UndoError::Record(error)) if progress.committed => {
            return Err(UndoError::Unfinished(Box::new(error)));
        }
        Err(error) => return Err(error),
    };
    let resend_failure = match released {
        Ok(()) => None,
        Err(error) if is_resent => Some(resend_failure(&error)),
        Err(error) => {
            tracing::error!(
                %session_id,
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "opening the lead's next turn after an undo failed"
            );
            None
        }
    };
    if let SessionRestoreOutcome::RestoreFinished { restored, .. } = &outcome {
        // The unanswered question keeps its id. Its next answer reviews the current
        // preview and may require different consent after the original stops.
        if answering_question && !restored.has_conversation() {
            return Ok(outcome);
        }
        let sequence = selected.expect("a completed restore read its point");
        return finish_restore(
            steps,
            identity.clone(),
            request.target.clone(),
            sequence,
            outcome,
            resend_failure,
            progress.committed || progress.staged,
        )
        .await;
    }
    Ok(outcome)
}

fn publication_unconfirmed(error: &QueueError) -> bool {
    matches!(error, QueueError::Refused(refused) if refused.source.as_deref().is_some_and(|error| {
        matches!(error.downcast_ref::<PutBackError>(), Some(PutBackError::Unconfirmed(_)))
    }))
}

async fn finish_restore(
    steps: &impl UndoSteps,
    identity: RestoreIdentity,
    target: SessionRestoreTarget,
    sequence: i64,
    mut outcome: SessionRestoreOutcome,
    resend_failure: Option<SessionRestoreFailure>,
    committed: bool,
) -> Result<SessionRestoreOutcome, UndoError> {
    let mut waits = RETRY_WAITS.into_iter().take(3);
    loop {
        let attempt = steps
            .finish(
                identity.clone(),
                target.clone(),
                sequence,
                &mut outcome,
                resend_failure.clone(),
            )
            .await;
        let Err(error) = attempt else { break };
        if let Ok(Some(saved)) = steps.read_outcome(identity.clone()).await {
            return Ok(saved);
        }
        if let Some(delay) = waits.next().filter(|_| recovery::database_busy(&error)) {
            sleep(delay).await;
            continue;
        }
        return Err(if committed {
            UndoError::Unfinished(Box::new(error))
        } else {
            error.into()
        });
    }
    Ok(outcome)
}

/// Preserve the same refusal when an edit returns immediately or after a restart.
pub(super) fn resend_failure(error: &QueueError) -> SessionRestoreFailure {
    SessionRestoreFailure {
        code: outcome::queue_refusal(error),
        reason: reason_of(error),
    }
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

struct RestoreProgress<'a> {
    identity: &'a RestoreIdentity,
    selected: Option<i64>,
    committed: bool,
    staged: bool,
}

// The undo's steps under its `hold`, up to the release.
async fn run_held<Steps: UndoSteps>(
    steps: &Steps,
    hold: &mut Steps::Hold,
    request: &SessionRestoreRequest,
    scope: UndoScope<'_>,
    companions: Option<RollbackCompanions>,
    progress: &mut RestoreProgress<'_>,
) -> Result<HeldUndo, UndoError> {
    let session_id = request.session_id;
    let undo_key = progress.identity.key.clone();
    let requested = request.scope;
    let has_conversation = requested != SessionRestoreScope::Files;
    // A recorded cut removed the original point. Resume from the checkpoint the key kept.
    let recorded = if has_conversation {
        recorded_cut(steps, session_id, &undo_key).await?
    } else {
        None
    };
    progress.committed |= recorded.is_some();
    // A committed request consumes only its preserved selection. It cannot
    // stop new work, prepare another file plan or visit the provider again.
    if let Some(files) = scope.files()
        && (recorded.is_some() || !has_conversation)
        && let Some(resumed) = files.resume(progress.identity, recorded.as_ref()).await?
    {
        progress.committed = true;
        progress.selected = Some(resumed.sequence);
        let result = if resumed.changed {
            recorded_files_answer(resumed.result)
        } else {
            resumed.result
        };
        let resend = if resumed.may_resend && !resumed.changed && recovery::ready_to_resend(&result)
        {
            recorded.as_ref().and_then(|cut| cut.resend.clone())
        } else {
            None
        };
        return Ok(HeldUndo {
            outcome: restore_outcome(requested, recorded.map(|cut| Ok(cut.draft)), Some(result)),
            resend,
        });
    }
    if let Some(cut) = recorded {
        if scope.files().is_some() || cut.resend.is_some() {
            return Err(UndoError::PendingCut);
        }
        progress.selected = Some(cut.checkpoint.stop_sequence());
        return Ok(HeldUndo {
            outcome: restore_outcome(requested, Some(Ok(cut.draft)), None),
            resend: None,
        });
    }
    let companions = companions.ok_or(UndoError::Superseded)?;
    let point = steps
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
        })?;
    let after_sequence = point.after_sequence();
    progress.selected = Some(after_sequence);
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
    let provider_cut = if has_conversation {
        Some(
            steps
                .read_provider_cut(session_id, &point.reach)
                .await
                .map_err(|error| UndoError::ProviderRead(Box::new(error)))?,
        )
    } else {
        None
    };
    if let Some(edit) = &point.resend {
        // The writer arbitrates against both sending routes after the slow
        // preview reads, before the first stop or interruption can take effect.
        steps
            .stage_resend(progress.identity.clone(), edit.clone())
            .await?;
        progress.staged = true;
    }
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
            return Ok(failed_after_stops(scope, &UndoStepFailure::Stops(error)));
        }
    }
    // From here a failure reports, since something may already have stopped.
    held_after_stops(
        steps,
        hold,
        &mut progress.committed,
        HeldAfterStops {
            session_id,
            scope,
            identity: progress.identity,
            companions,
            point,
            provider_cut,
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
    committed: &mut bool,
    held: HeldAfterStops<'_, Steps::Reach>,
) -> Result<HeldUndo, UndoError> {
    let HeldAfterStops {
        session_id,
        scope,
        identity,
        mut companions,
        point,
        provider_cut,
        live_turn,
        restart,
    } = held;
    let undo_key = identity.key.clone();
    let requested = scope.requested();
    let after_sequence = point.after_sequence();
    if steps.is_live(session_id)
        && let Err(error) = steps.settle_held_calls(session_id, after_sequence).await
    {
        return Ok(failed_after_stops(
            scope,
            &UndoStepFailure::HeldCalls(error),
        ));
    }
    if let Some(run_id) = live_turn
        && let Err(error) = steps.interrupt(run_id, undo_key.clone()).await
    {
        return Ok(failed_after_stops(
            scope,
            &UndoStepFailure::Interrupt(error),
        ));
    }
    let prepared = if let Some(files) = scope.files() {
        let (statement, apply) = match files.prepare(&point.checkpoint, identity).await {
            Ok(prepared) => prepared,
            Err(failure) => {
                let conversation = provider_cut.map(|_| Err(failure.clone()));
                return Ok(HeldUndo {
                    outcome: restore_outcome(
                        requested,
                        conversation,
                        Some(FilesPutBack::Failed(failure)),
                    ),
                    resend: None,
                });
            }
        };
        companions.write.statements.extend(statement);
        Some(apply)
    } else {
        None
    };
    let mut conversation = None;
    let mut resend = None;
    if let Some(provider_cut) = provider_cut {
        let reach = point.reach;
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
            Err(error @ ConversationCutError::Fence(_)) => {
                // Rollback committed before the provider cursor failed. Recover
                // the exact draft, keeping the edit out of the uncertain stream.
                let saved = recorded_cut(steps, session_id, &undo_key)
                    .await?
                    .filter(|saved| saved.checkpoint == point.checkpoint)
                    .ok_or(UndoError::PendingCut)?;
                tracing::warn!(
                    %session_id,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "the applied undo could not fence its provider cursor"
                );
                Ok(saved.draft)
            }
            Err(
                error @ (ConversationCutError::Unrecorded(_)
                | ConversationCutError::ForkUnrecorded(_)),
            ) => {
                // No committed cut. Only the ordinary provider read can decide
                // whether the next attempt must adopt the existing rewind.
                return Err(UndoError::ProviderRead(Box::new(error)));
            }
            Err(ConversationCutError::Superseded) => {
                return Ok(failed_after_stops(scope, &UndoStepFailure::Superseded));
            }
            Err(error) => Err(SessionRestoreFailure {
                code: outcome::cut_refusal(&error),
                reason: reason_of(&error),
            }),
        });
    }
    *committed =
        matches!(conversation, Some(Ok(_))) || conversation.is_none() && prepared.is_some();
    let put_back = match (prepared, &conversation) {
        (Some(_), Some(Err(reason))) => Some(FilesPutBack::Failed(reason.clone())),
        (Some(apply), _) => Some(apply.await?),
        (None, _) => None,
    };
    if *committed
        && let Some(files) = &put_back
        && let Err(error) = steps.record_files(identity.clone(), files.clone()).await
    {
        tracing::warn!(
            %session_id,
            error = &RedactedError::new(&error) as &(dyn Error + 'static),
            "saving the file result with the final receipt"
        );
        resend = None;
    }
    if put_back
        .as_ref()
        .is_some_and(|files| !recovery::ready_to_resend(files))
    {
        resend = None;
    }
    Ok(HeldUndo {
        outcome: restore_outcome(requested, conversation, put_back),
        resend,
    })
}

#[cfg(test)]
mod tests;
