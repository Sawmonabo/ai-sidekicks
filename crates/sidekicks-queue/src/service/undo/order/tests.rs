//! The undo's one order: its steps in order, one undo of a session at a time, a retry after a
//! recorded cut answered applied, its files finished and its resend sent, the hold let go after a
//! failure at each step, a failure after the stops reported, a pausing lead waited out within its
//! bound, a grown set of stops answered with nothing moved, and what each scope's cut and
//! put-back report.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use sidekicks_contracts::event::envelope::{SourceEpoch, SourcePosition};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreFailures, SessionRestoreFileOutcome,
    SessionRestoreOutcome, SessionRestoreRequest, SessionRestoreResend, SessionRestoreScope,
    SessionRestoreStops, SessionRestoreTarget, SessionRestoredScope, SnapshotId,
};
use sidekicks_contracts::transcript::turn_attribution::EpochPosition;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::command::running_set::mint_output_id;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_session::checkpoints::restore_cuts::{FilesPutBack, RecordedCut};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::interventions::service::InterventionError;
use sidekicks_session::queue_store::CurrentLeadRun;
use sidekicks_session::run::engine::undo::RollbackCompanions;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::test_session_id;

use super::{UndoError, UndoFiles, UndoPoint, UndoSource, UndoSteps, run_undo};
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::service::undo::reach::UndoReach;
use crate::service::undo::{ConversationCut, ConversationCutError, ProviderCut};
use crate::undo::{UndoStopError, UndoStopSet};

/// The point's run position in the stand-in's reach.
const POINT_POSITION: u64 = 3;

/// The point the stand-in's undo goes back to.
const POINT: i64 = 7;

/// The steps a whole undo of a running lead takes, in the one order.
const WHOLE_UNDO: [Step; 19] = [
    Step::Hold,
    Step::ReadRecordedCut,
    Step::ReadPoint,
    Step::ReadLead,
    Step::WaitOutPause,
    Step::ReadLead,
    Step::CloseFork,
    Step::MakeLive,
    Step::ReadProviderCut,
    Step::Stage,
    Step::Stop,
    Step::Settle,
    Step::Interrupt,
    Step::CaptureAfter,
    Step::Cut,
    Step::PutBack,
    Step::RecordFiles,
    Step::Release,
    Step::Unstage,
];

/// One step an undo took, as the stand-in recorded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Hold,
    ReadRecordedCut,
    ReadPoint,
    ReadLead,
    WaitOutPause,
    CloseFork,
    MakeLive,
    ReadProviderCut,
    Stop,
    Settle,
    Interrupt,
    CaptureAfter,
    Stage,
    Cut,
    PutBack,
    RecordFiles,
    Release,
    Unstage,
}

/// Steps that record themselves in order, `failing` failing as its step fails, the lead read in
/// each of `lead_states` in turn, the last one standing, any pause or resume waited out over
/// `pause_wait`, the stops answering `grown` as more than the person agreed to, and the undo's
/// key holding what `recorded` says of a recorded cut.
struct RecordingSteps {
    taken: Mutex<Vec<Step>>,
    saved: Mutex<HashMap<RestoreIdentity, SessionRestoreOutcome>>,
    failing: Option<Step>,
    run_id: RunId,
    lead_states: Mutex<VecDeque<RunState>>,
    pause_wait: Duration,
    visible_stops: UndoStopSet,
    grown: Option<SessionRestoreStops>,
    recorded: Option<RecordedCut>,
    recorded_files: Option<FilesPutBack>,
    is_live: Mutex<bool>,
    released_resends: Mutex<Vec<Option<SessionRestoreResend>>>,
}
/// A files leg that records its steps on `steps`, its capture failing when `steps` fails it.
struct RecordingFiles<'steps> {
    steps: &'steps RecordingSteps,
}

// An undo of a running lead in a session with no live process takes every step once, in the one
// order: the hold, the recorded cut looked for, the point, the lead's pause or resume waited out
// and the lead read again, a fork an earlier cut left unrecorded closed, the process opened, the
// provider asked whether it already cut, the resend kept, the stops, the held calls' settle,
// the lead's interrupt, the after-captures, the cut, the put-back and its record, the release
// and the kept resend retired at completion. Killed by any two steps swapped and by any step skipped.
#[tokio::test]
async fn an_undo_takes_its_steps_in_the_one_order() {
    let steps = RecordingSteps::new(&[RunState::Running]);
    let files = RecordingFiles { steps: &steps };

    let first = request();
    let undos = KeyedLock::new();
    let original = run_undo(
        &steps,
        &undos,
        &first,
        device(),
        &files,
        UndoSource::Control(None),
    )
    .await
    .expect("every step succeeds");
    let repeated = run_undo(
        &steps,
        &undos,
        &first,
        device(),
        &files,
        UndoSource::Control(None),
    )
    .await
    .expect("a saved result");
    assert_eq!(original, repeated);
    assert_eq!(lock(&steps.released_resends).len(), 1, "one edited send");

    assert_eq!(steps.taken(), WHOLE_UNDO);
}

// Two undos of one session run one after the other: the second takes its hold, its point and its
// key only once the first has let its hold go, though the first waits out a pause on the way; the
// second finds the process the first opened. Killed by the session's undos left to run at once,
// where the second's steps fall among the first's.
#[tokio::test(start_paused = true)]
async fn two_undos_of_one_session_run_one_after_the_other() {
    let mut steps = RecordingSteps::new(&[RunState::Running]);
    steps.pause_wait = Duration::from_secs(5);
    let files = RecordingFiles { steps: &steps };
    let undos = KeyedLock::new();

    let first_request = request();
    let second_request = SessionRestoreRequest {
        session_id: first_request.session_id,
        ..request()
    };

    let (first, second) = tokio::join!(
        run_undo(
            &steps,
            &undos,
            &first_request,
            device(),
            &files,
            UndoSource::Control(None)
        ),
        run_undo(
            &steps,
            &undos,
            &second_request,
            device(),
            &files,
            UndoSource::Control(None)
        ),
    );

    first.expect("the first undo applies");
    second.expect("the second undo applies");
    let second_undo = WHOLE_UNDO.iter().filter(|step| **step != Step::MakeLive);
    let expected: Vec<Step> = WHOLE_UNDO.iter().chain(second_undo).copied().collect();
    assert_eq!(steps.taken(), expected);
}

// A retry uses only the saved file selection. A later turn protects its checkout
// and prevents the stale edit from being sent. The verified partial result remains.
#[rstest]
#[case::files_recorded(Some(FilesPutBack::Restored(file_outcome())), false)]
#[case::files_not_recorded(None, false)]
#[case::turn_started_since_a_partial_put_back(
    Some(FilesPutBack::Partial { outcome: file_outcome(), failure: failure("one file failed") }),
    true
)]
#[tokio::test]
async fn a_retry_after_its_recorded_cut_answers_applied_and_cuts_nothing(
    #[case] recorded_files: Option<FilesPutBack>,
    #[case] is_lead_turn_started_since: bool,
) {
    let is_files_recorded = recorded_files.is_some();
    let mut steps = RecordingSteps::new(&[RunState::Running]);
    steps.recorded_files = recorded_files;
    steps.recorded = Some(RecordedCut {
        checkpoint: reach_at_point(steps.run_id).checkpoint,
        draft: vec![edited()],
        resend: Some(edited()),
        cursor_result: Some(Ok(())),
        is_lead_turn_started_since,
    });
    let files = RecordingFiles { steps: &steps };

    let undone = run_undo(
        &steps,
        &KeyedLock::new(),
        &request(),
        device(),
        &files,
        UndoSource::Control(None),
    )
    .await;

    let undone = undone.expect("a recorded cut answers");
    assert_eq!(
        undone,
        SessionRestoreOutcome::RestoreFinished {
            draft_files: Vec::new(),
            resend: None,
            draft: vec![edited()],
            requested: SessionRestoreScope::ConversationAndFiles,
            restored: SessionRestoredScope::ConversationAndFiles,
            files: Some(file_outcome()),
            failures: is_lead_turn_started_since.then(|| SessionRestoreFailures {
                conversation: None,
                resend: None,
                files: Some(failure(
                    "The session changed before Undo could finish restoring these files. \
                     one file failed"
                )),
            }),
        }
    );
    let finished: &[Step] = if is_files_recorded || is_lead_turn_started_since {
        &[]
    } else {
        &[Step::PutBack, Step::RecordFiles]
    };
    assert_eq!(
        steps.taken(),
        [
            &[Step::Hold, Step::ReadRecordedCut][..],
            finished,
            &[Step::Release, Step::Unstage][..]
        ]
        .concat()
    );
    assert_eq!(
        *lock(&steps.released_resends),
        [(!is_lead_turn_started_since).then(edited)]
    );
}

// More running after the point than the person agreed to stop answers what would stop now, with
// nothing stopped, interrupted or cut and the hold let go. Killed by the grown set read as a
// failure and by the undo carrying on past it.
#[tokio::test]
async fn a_grown_set_of_stops_answers_it_and_moves_nothing() {
    let grown = SessionRestoreStops {
        command_output_ids: vec![mint_output_id()],
        ..SessionRestoreStops::default()
    };
    let mut steps = RecordingSteps::new(&[RunState::Running]);
    steps.grown = Some(grown.clone());
    let files = RecordingFiles { steps: &steps };

    let undone = run_undo(
        &steps,
        &KeyedLock::new(),
        &request(),
        device(),
        &files,
        UndoSource::Control(None),
    )
    .await;

    assert_eq!(
        undone.expect("a grown set is an answer"),
        SessionRestoreOutcome::StopsChanged { stops: grown }
    );
    assert_eq!(
        steps.taken(),
        [&WHOLE_UNDO[..11], &[Step::Release, Step::Unstage][..]].concat()
    );
}

#[tokio::test]
async fn replacing_a_consented_command_refuses_the_undo_before_anything_moves() {
    let first = mint_output_id();
    let second = mint_output_id();
    let consented = UndoStopSet {
        commands: vec![first, second],
        ..UndoStopSet::default()
    }
    .named_stops();
    let mut steps = RecordingSteps::new(&[RunState::Running]);
    steps.visible_stops.commands = vec![first, second];
    assert!(!steps.visible_stops.has_grown_past(&consented));
    steps.visible_stops.commands.truncate(1);
    assert!(!steps.visible_stops.has_grown_past(&consented));
    steps.visible_stops.commands.push(mint_output_id());
    let files = RecordingFiles { steps: &steps };
    let request = SessionRestoreRequest {
        stops: consented,
        ..request()
    };

    let undone = run_undo(
        &steps,
        &KeyedLock::new(),
        &request,
        device(),
        &files,
        UndoSource::Control(None),
    )
    .await;

    assert_eq!(
        undone.expect("a substituted command asks for new consent"),
        SessionRestoreOutcome::StopsChanged {
            stops: steps.visible_stops.named_stops()
        }
    );
    assert_eq!(
        steps.taken(),
        [&WHOLE_UNDO[..6], &[Step::Release][..]].concat()
    );
}

impl RecordingSteps {
    fn new(lead_states: &[RunState]) -> Self {
        Self {
            taken: Mutex::new(Vec::new()),
            saved: Mutex::new(HashMap::new()),
            failing: None,
            run_id: new_run_id(),
            lead_states: Mutex::new(lead_states.iter().copied().collect()),
            pause_wait: Duration::ZERO,
            visible_stops: UndoStopSet::default(),
            grown: None,
            recorded: None,
            recorded_files: None,
            is_live: Mutex::new(false),
            released_resends: Mutex::new(Vec::new()),
        }
    }

    fn take(&self, step: Step) -> bool {
        lock(&self.taken).push(step);
        self.failing == Some(step)
    }

    fn taken(&self) -> Vec<Step> {
        lock(&self.taken).clone()
    }
}

impl UndoSteps for RecordingSteps {
    type Hold = ();
    type Reach = ();

    fn read_outcome(
        &self,
        identity: RestoreIdentity,
    ) -> BoxFuture<'_, Result<Option<SessionRestoreOutcome>, UndoError>> {
        async move { Ok(lock(&self.saved).get(&identity).cloned()) }.boxed()
    }

    fn finish<'a>(
        &'a self,
        identity: RestoreIdentity,
        _target: SessionRestoreTarget,
        _sequence: i64,
        outcome: &'a mut SessionRestoreOutcome,
        _resend_failure: Option<SessionRestoreFailure>,
    ) -> BoxFuture<'a, Result<(), QueueError>> {
        async move {
            self.take(Step::Unstage);
            assert!(
                lock(&self.saved)
                    .insert(identity, outcome.clone())
                    .is_none()
            );
            Ok(())
        }
        .boxed()
    }

    fn may_restart(_reach: &()) -> bool {
        false
    }

    fn agree_to_restart(_hold: &mut ()) {
        panic!("the in-place test driver cannot restart");
    }

    fn hold(&self, _session_id: SessionId, _undo_key: ClientUuid) -> BoxFuture<'_, ()> {
        self.take(Step::Hold);
        async {}.boxed()
    }

    fn read_recorded_cut(
        &self,
        _session_id: SessionId,
        _undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<Option<RecordedCut>, QueueError>> {
        self.take(Step::ReadRecordedCut);
        let answer = self.recorded.clone();
        async move { Ok(answer) }.boxed()
    }

    fn read_point(
        &self,
        _session_id: SessionId,
        _target: SessionRestoreTarget,
        _scope: SessionRestoreScope,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'_, Result<UndoPoint<()>, ConversationCutError>> {
        let answer = if self.take(Step::ReadPoint) {
            Err(ConversationCutError::NoCheckpoint { source: None })
        } else {
            Ok(UndoPoint {
                checkpoint: reach_at_point(self.run_id).checkpoint,
                resend: edited.clone(),
                edited,
                reach: (),
            })
        };
        async move { answer }.boxed()
    }

    fn read_lead(
        &self,
        _session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<CurrentLeadRun>, QueueError>> {
        let answer = if self.take(Step::ReadLead) {
            Err(QueueError::DrainEnded)
        } else {
            let mut states = lock(&self.lead_states);
            let state = if states.len() > 1 {
                states.pop_front()
            } else {
                states.front().copied()
            };
            Ok(state.map(|state| CurrentLeadRun {
                run_id: self.run_id,
                state,
            }))
        };
        async move { answer }.boxed()
    }

    fn wait_out_pause(&self, _run_id: RunId) -> BoxFuture<'_, ()> {
        let wait = self.pause_wait;
        async move {
            tokio::time::sleep(wait).await;
            self.take(Step::WaitOutPause);
        }
        .boxed()
    }

    fn is_live(&self, _session_id: SessionId) -> bool {
        *lock(&self.is_live)
    }

    fn read_stops(
        &self,
        _session_id: SessionId,
        _after_sequence: i64,
    ) -> BoxFuture<'_, Result<UndoStopSet, UndoStopError>> {
        async { Ok(self.visible_stops.clone()) }.boxed()
    }

    fn close_unrecorded_fork(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        let answer = if self.take(Step::CloseFork) {
            Err(ProviderSessionError::NotOpen { session_id })
        } else {
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn make_live(
        &self,
        session_id: SessionId,
        _run_id: RunId,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        let answer = if self.take(Step::MakeLive) {
            Err(ProviderSessionError::NotOpen { session_id })
        } else {
            *lock(&self.is_live) = true;
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn read_provider_cut<'a>(
        &'a self,
        _session_id: SessionId,
        _reach: &'a (),
    ) -> BoxFuture<'a, Result<ProviderCut, ConversationCutError>> {
        let answer = if self.take(Step::ReadProviderCut) {
            Err(ConversationCutError::NoLiveBinding)
        } else {
            Ok(ProviderCut::ToMake)
        };
        async move { answer }.boxed()
    }

    fn stop(
        &self,
        _session_id: SessionId,
        after_sequence: i64,
        _consented: SessionRestoreStops,
    ) -> BoxFuture<'_, Result<(), UndoStopError>> {
        assert_eq!(after_sequence, POINT, "the stops start at the point");
        let answer = if self.take(Step::Stop) {
            Err(UndoStopError::PointNotFound { sequence: POINT })
        } else if let Some(grown) = &self.grown {
            Err(UndoStopError::Grew {
                stops: grown.clone(),
            })
        } else {
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn settle_held_calls(
        &self,
        session_id: SessionId,
        after_sequence: i64,
    ) -> BoxFuture<'_, Result<(), ProviderSessionError>> {
        assert_eq!(after_sequence, POINT, "the settle starts at the point");
        let answer = if self.take(Step::Settle) {
            Err(ProviderSessionError::NotOpen { session_id })
        } else {
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn interrupt(
        &self,
        run_id: RunId,
        undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), InterventionError>> {
        let answer = if self.take(Step::Interrupt) {
            Err(InterventionError::Unsaved {
                run_id,
                key: undo_key.as_str().to_owned(),
            })
        } else {
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn stage_resend(
        &self,
        _identity: RestoreIdentity,
        _resend: SessionRestoreResend,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        let answer = if self.take(Step::Stage) {
            Err(QueueError::DrainEnded)
        } else {
            Ok(())
        };
        async move { answer }.boxed()
    }

    fn cut<'a>(
        &'a self,
        _hold: &'a (),
        _reach: &'a (),
        _companions: RollbackCompanions,
        _provider_cut: ProviderCut,
        edited: Option<SessionRestoreResend>,
    ) -> BoxFuture<'a, Result<ConversationCut, ConversationCutError>> {
        let answer = if self.take(Step::Cut) {
            Err(ConversationCutError::Superseded)
        } else {
            Ok(ConversationCut::Applied {
                rollbacks: Vec::new(),
                reach: Box::new(reach_at_point(self.run_id)),
                resend: edited,
            })
        };
        async move { answer }.boxed()
    }

    fn record_files(
        &self,
        _identity: RestoreIdentity,
        files: FilesPutBack,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        self.take(Step::RecordFiles);
        assert_eq!(files, FilesPutBack::Restored(file_outcome()));
        async { Ok(()) }.boxed()
    }

    fn release(
        &self,
        _hold: (),
        resend: Option<SessionRestoreResend>,
        _device_id: DeviceId,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        self.take(Step::Release);
        lock(&self.released_resends).push(resend);
        async { Ok(()) }.boxed()
    }

    fn unstage_resend(
        &self,
        _session_id: SessionId,
        _undo_key: ClientUuid,
    ) -> BoxFuture<'_, Result<(), QueueError>> {
        self.take(Step::Unstage);
        async { Ok(()) }.boxed()
    }
}

impl UndoFiles for RecordingFiles<'_> {
    fn resume<'a>(
        &'a self,
        _identity: &'a RestoreIdentity,
        cut: Option<&'a RecordedCut>,
    ) -> BoxFuture<'a, Result<Option<super::recovery::ResumedFiles>, super::UndoError>> {
        async move {
            let Some(cut) = cut else { return Ok(None) };
            let result = self.steps.recorded_files.clone().unwrap_or_else(|| {
                self.steps.take(Step::PutBack);
                self.steps.take(Step::RecordFiles);
                FilesPutBack::Restored(file_outcome())
            });
            Ok(Some(super::recovery::ResumedFiles {
                sequence: cut.checkpoint.stop_sequence(),
                result,
                changed: cut.is_lead_turn_started_since,
                may_resend: true,
            }))
        }
        .boxed()
    }

    fn prepare<'a>(
        &'a self,
        checkpoint: &'a Checkpoint,
        _identity: &'a RestoreIdentity,
    ) -> BoxFuture<'a, Result<super::restore::PreparedUndo<'a>, SessionRestoreFailure>> {
        async move {
            assert_eq!(checkpoint.message_sequence.get(), POINT.unsigned_abs());
            if self.steps.take(Step::CaptureAfter) {
                return Err(failure("the capture failed"));
            }
            let apply = async move {
                self.steps.take(Step::PutBack);
                Ok(FilesPutBack::Restored(file_outcome()))
            }
            .boxed();
            Ok((None, apply))
        }
        .boxed()
    }
}

/// The reach the stand-in's point reads: the checkpoint before a message of `run_id` at [`POINT`].
fn reach_at_point(run_id: RunId) -> UndoReach {
    let message_id = QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id");
    UndoReach {
        checkpoint: Checkpoint {
            boundary: sidekicks_session::checkpoints::store::CheckpointBoundary::BeforeMessage,
            checkpoint_id: SnapshotId::new(mint_uuid_v7().to_string()).expect("a snapshot id"),
            session_id: test_session_id(),
            message_sequence: SafeInt::new(POINT.unsigned_abs()).expect("a small sequence"),
            run_id,
            turn_number: SafeInt::new(1).expect("a turn number"),
            turn: EpochPosition {
                epoch: SourceEpoch(SafeInt::ZERO),
                position: SourcePosition(SafeInt::new(POINT_POSITION).expect("a position")),
            },
        },
        pressed_message_id: Some(message_id),
        opening: None,
        cut_messages: Vec::new(),
    }
}

fn failure(reason: &str) -> SessionRestoreFailure {
    SessionRestoreFailure {
        code: sidekicks_contracts::jsonrpc::refusal::RefusalCode::SessionRestoreFailed,
        reason: NonEmptyText::new(reason.to_owned()).expect("a reason has words"),
    }
}

fn file_outcome() -> SessionRestoreFileOutcome {
    SessionRestoreFileOutcome {
        restored_file_count: SafeInt::new(2).expect("a small count"),
        restored_line_count: SafeInt::new(9).expect("a small count"),
        skipped: Vec::new(),
    }
}

fn edited() -> SessionRestoreResend {
    SessionRestoreResend {
        content: MessageText::new("Try the other client".to_owned()).expect("words"),
        attachments: None,
        skills: None,
        mentions: Vec::new(),
        file_mentions: Vec::new(),
        output_speed_for_turn: None,
    }
}

fn device() -> DeviceId {
    DeviceId::new("device-1".to_owned()).expect("a test device id")
}

fn request() -> SessionRestoreRequest {
    SessionRestoreRequest {
        session_id: test_session_id(),
        target: SessionRestoreTarget::Snapshot {
            snapshot_id: SnapshotId::new(mint_uuid_v7().to_string()).expect("a snapshot id"),
        },
        scope: SessionRestoreScope::ConversationAndFiles,
        client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string()).expect("a client key"),
        include_also_changed: Vec::new(),
        compared_files: Vec::new(),
        stops: SessionRestoreStops::default(),
        restart_agreed: None,
        resend: Some(edited()),
    }
}
