//! A provider helper has no lead turn to undo. Keep the session undo order and durable
//! file protocol, without holding, stopping or releasing a different conversation.

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::restore::{
    SessionRestoreOutcome, SessionRestorePreviewResponse, SessionRestoreRequest,
    SessionRestoreScope, SessionRestoreStops, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::native_helpers::{HelperRewind, HelperRewindResult};
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading};
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::restore_cuts::{
    FilesPutBack, RecordedCut, record_cut_statement,
};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::run_statement;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::time::sleep;

use super::{
    UndoError, UndoFiles, UndoService, UndoSource, UndoSteps, finish_restore,
    publication_unconfirmed, recorded_cut, recorded_files_answer, restore_outcome, run_undo,
};
use crate::error::QueueError;

/// The server's fresh reading. A client can consent to the digest but cannot supply a thread.
pub struct HelperRestore {
    /// Waiting child and its exact version.
    pub live: LiveRun,
    /// The child's provider.
    pub provider: ProviderId,
    /// Local agreement used to check the provider again after all waits.
    pub params: ReadRecordParams,
    /// Owned file calls only, keyed by the original question.
    pub point: Checkpoint,
    /// Provider suffix included in the preview digest.
    pub proof: Sha256Hex,
    /// Only this native conversation can be reverted.
    pub target: HelperRewind,
    /// The guard, resolution and any local unseen markers.
    pub write: RunWriteCompanions,
}

/// Bind the content and order of the provider suffix, including a changed tool result
/// under a reused id. Exclude delivery timestamps and local event ids.
pub fn record_proof(
    params: &ReadRecordParams,
    target: &HelperRewind,
    reading: &RecordReading,
) -> Option<Sha256Hex> {
    let mut steps = Vec::new();
    for step in &reading.provider_steps {
        let mut rows = Vec::new();
        for row in &step.rows {
            rows.push((row.event_type(), row.clone().into_read_content().ok()?));
        }
        steps.push((&step.provider_id, &step.cut_before_turn, rows));
    }
    digest_canonical_json(
        &serde_json::to_value((
            params.session_id,
            params.run_id,
            &params.binding_id,
            &target.account,
            &target.root,
            &target.helper,
            &target.ancestors,
            reading.agreed_anchor.as_ref().map(|anchor| anchor.sequence),
            &reading.missing_turn_openings,
            steps,
        ))
        .ok()?,
    )
    .ok()
}

impl UndoService {
    /// Read just the verified captures of this helper, even with no local opener.
    pub async fn preview_helper(
        &self,
        helper: &HelperRestore,
        files: &CheckpointFiles,
    ) -> Result<SessionRestorePreviewResponse, UndoError> {
        let point = &helper.point;
        let mut preview = SessionRestorePreviewResponse {
            opening_words: Some("this Sidekick’s extra work".to_owned()),
            ..SessionRestorePreviewResponse::default()
        };
        files
            .preview(
                point,
                &mut preview,
                session_read_bound(
                    &*self.queue.read_damaged_from_sequence,
                    &point.session_id,
                    None,
                ),
            )
            .await
            .map_err(|error| UndoError::Files(Box::new(error)))?;
        Ok(preview)
    }

    // Deliberately classify both live answers and accepted grants from the run row.
    // Missing input or a missing plan must never fall back to a session-level cut.
    pub(super) async fn run_restore(
        &self,
        request: &SessionRestoreRequest,
        device: DeviceId,
        files: &dyn UndoFiles,
        source: UndoSource<'_>,
    ) -> Result<SessionRestoreOutcome, UndoError> {
        let run = match &source {
            UndoSource::Control(answer) => answer.as_ref().map(|answer| answer.run_id),
            UndoSource::Interrupted(grant) => grant.recovery.as_ref().map(|(run, _)| *run),
        };
        if let Some(run) = run {
            let session = request.session_id;
            let row = self
                .queue
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(RunStateReader::new(reader).read_run_parentage(&run)?)
                })
                .await?
                .filter(|row| row.session_id == session)
                .ok_or(UndoError::Superseded)?;
            if row.parent_run_id.is_some() {
                return self
                    .restore_helper(run, request, &device, files, source)
                    .await;
            }
            if !matches!(
                request.target,
                SessionRestoreTarget::AfterTurn { .. } | SessionRestoreTarget::Message { .. }
            ) || matches!(&source, UndoSource::Control(Some(answer)) if answer.helper.is_some())
            {
                return Err(UndoError::Superseded);
            }
        }
        run_undo(self, &self.queue.undos, request, device, files, source).await
    }

    // The checkout and capture waits can span a new delivery or a provider move.
    // Reread the provider first, then verify that the exact guarded local state survives.
    async fn verify_helper(
        &self,
        plan: &HelperRestore,
    ) -> Result<std::sync::Arc<dyn ProviderDriver>, UndoError> {
        let run = plan.point.run_id;
        let session = plan.point.session_id;
        if plan.target.run_id != run
            || plan.target.session_id != session
            || plan.params.run_id != run
            || plan.params.session_id != session
            || plan.params.binding_id != plan.target.binding_id
            || plan.params.subagent_id.as_ref() != Some(&plan.target.helper)
        {
            return Err(UndoError::Superseded);
        }
        let driver = self
            .queue
            .providers
            .lookup(&plan.provider)
            .map_err(QueueError::from)?;
        let reading = driver
            .read_record_after(plan.params.clone())
            .await
            .map_err(QueueError::from)?;
        if record_proof(&plan.params, &plan.target, &reading).as_ref() != Some(&plan.proof) {
            return Err(UndoError::Superseded);
        }
        let guards = plan.write.statements.clone();
        let live = plan.live.clone();
        let params = plan.params.clone();
        let owns = self
            .queue
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let runs = RunStateReader::new(&snapshot);
                if live.is_lead()
                    || live.run_id != run
                    || live.run.state != RunState::WaitingForInput
                    || runs.read_run(&run)?.as_ref() != Some(&live.run)
                    || read_run_provider(&snapshot, &run)?.is_none_or(|bound| {
                        bound.independent_owner.is_some() || bound.binding_id != params.binding_id
                    })
                    || !runs
                        .list_live_run_resumes(&session)?
                        .into_iter()
                        .any(|entry| {
                            entry.run_id == run
                                && !entry.is_stopping
                                && entry.subagent_id == params.subagent_id
                        })
                {
                    return Ok::<_, QueueError>(false);
                }
                for guard in guards {
                    if run_statement(&snapshot, &guard)?.row_count != 1 {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
            .await?;
        if !owns {
            return Err(UndoError::Superseded);
        }
        Ok(driver)
    }

    async fn restore_helper(
        &self,
        run: RunId,
        request: &SessionRestoreRequest,
        device: &DeviceId,
        files: &dyn UndoFiles,
        source: UndoSource<'_>,
    ) -> Result<SessionRestoreOutcome, UndoError> {
        let session = request.session_id;
        let _one_undo = self.queue.undos.acquire(session).await;
        let (identity, plan) = match source {
            UndoSource::Control(Some(answer))
                if answer.settlement.is_none() && answer.consent.restart_stops.is_none() =>
            {
                (
                    RestoreIdentity::new(request, device, Some((run, &answer.consent))),
                    answer.helper.take(),
                )
            }
            UndoSource::Interrupted(grant) => (grant.identity(), None),
            _ => return Err(UndoError::Superseded),
        };
        if request.scope != SessionRestoreScope::ConversationAndFiles
            || request.resend.is_some()
            || request.restart_agreed.is_some()
            || request.stops != SessionRestoreStops::default()
            || !matches!(&request.target, SessionRestoreTarget::Snapshot { snapshot_id } if snapshot_id.as_str() == identity.key.as_str())
        {
            return Err(UndoError::Superseded);
        }
        if let Some(saved) = self.read_outcome(identity.clone()).await? {
            return Ok(saved);
        }
        let valid = |point: &Checkpoint| {
            point.is_helper()
                && point.session_id == session
                && point.run_id == run
                && point.checkpoint_id.as_str() == identity.key.as_str()
        };
        let unfinished = |error| UndoError::Unfinished(Box::new(error));
        let (sequence, result) =
            if let Some(cut) = recorded_cut(self, session, &identity.key).await? {
                if !valid(&cut.checkpoint) || !cut.draft.is_empty() || cut.resend.is_some() {
                    return Err(UndoError::PendingCut);
                }
                resume_helper_files(files, &identity, &cut).await?
            } else {
                let plan = plan
                    .filter(|plan| valid(&plan.point))
                    .ok_or(UndoError::Superseded)?;
                let (freeze, apply) = match files.prepare(&plan.point, &identity).await {
                    Ok(prepared) => prepared,
                    Err(failure) => {
                        return Ok(restore_outcome(
                            request.scope,
                            Some(Err(failure.clone())),
                            Some(FilesPutBack::Failed(failure)),
                        ));
                    }
                };
                let driver = self.verify_helper(&plan).await?;
                let mut write = plan.write;
                write.statements.push(identity.record(None));
                write.statements.push(freeze.ok_or(UndoError::PendingCut)?);
                write.statements.push(record_cut_statement(
                    session,
                    &identity.key,
                    &plan.point,
                    &[],
                    None,
                ));
                match driver
                    .rewind_helper(plan.target, true)
                    .await
                    .map_err(QueueError::from)?
                {
                    HelperRewindResult::Applied => {}
                    HelperRewindResult::Unavailable(reason) => {
                        return Err(UndoError::HelperUnavailable(reason));
                    }
                    HelperRewindResult::Available => return Err(UndoError::Superseded),
                }
                let settled = self
                    .queue
                    .engine
                    .finalize_resumed_run(
                        &plan.live,
                        RunState::WaitingForInput,
                        ProviderTurnAnswer::Gone,
                        write,
                        None,
                    )
                    .await
                    .map_err(QueueError::from)?;
                if !settled.is_written {
                    return Err(UndoError::Superseded);
                }
                match apply.await {
                    Err(error) if publication_unconfirmed(&error) => {
                        // The durable cut now authorizes only the remaining frozen paths.
                        sleep(RETRY_WAITS[0]).await;
                        let cut = recorded_cut(self, session, &identity.key)
                            .await?
                            .filter(|cut| {
                                cut.checkpoint == plan.point
                                    && cut.draft.is_empty()
                                    && cut.resend.is_none()
                            })
                            .ok_or(UndoError::PendingCut)?;
                        resume_helper_files(files, &identity, &cut).await?
                    }
                    Err(error) => return Err(unfinished(error)),
                    Ok(result) => {
                        self.record_files(identity.clone(), result.clone())
                            .await
                            .map_err(unfinished)?;
                        (plan.point.stop_sequence(), result)
                    }
                }
            };
        let outcome = restore_outcome(request.scope, Some(Ok(Vec::new())), Some(result));
        finish_restore(
            self,
            identity,
            request.target.clone(),
            sequence,
            outcome,
            None,
            true,
        )
        .await
    }
}

async fn resume_helper_files(
    files: &dyn UndoFiles,
    identity: &RestoreIdentity,
    cut: &RecordedCut,
) -> Result<(i64, FilesPutBack), UndoError> {
    let unfinished = |error| UndoError::Unfinished(Box::new(error));
    let resumed = files
        .resume(identity, Some(cut))
        .await
        .map_err(|error| match error {
            UndoError::Record(error) => unfinished(error),
            other => other,
        })?
        .ok_or(UndoError::PendingCut)?;
    Ok((
        resumed.sequence,
        if resumed.changed {
            recorded_files_answer(resumed.result)
        } else {
            resumed.result
        },
    ))
}
