//! A provider helper has no lead turn to undo. Keep the session undo order and durable
//! file protocol, without holding, stopping or releasing a different conversation.

use std::error::Error;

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
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::native_helpers::{HelperRewind, HelperRewindResult};
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading};
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_session::checkpoints::put_back::CheckpointFiles;
use sidekicks_session::checkpoints::restore_cuts::{FilesPutBack, RecordedCut};
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::restores::{
    AcceptedRestore, HelperCut, RestoreIdentity,
};
use sidekicks_session::interventions::store::run_at_version_statement;
use sidekicks_session::run::read::{LiveRun, RunStateReader, read_run_provider};
use sidekicks_session::run::recovery::RecoveryRequest;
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
    /// Approved conversation and files, retained until the cut is confirmed.
    pub cut: HelperCut,
    /// The guard, resolution and any local unseen markers.
    pub write: RunWriteCompanions,
}

/// Bind agreement to the original owner and every local anchor. A changed
/// provider suffix cannot change what we expected the cut to retain.
pub fn agreement_proof(
    params: &ReadRecordParams,
    target: &HelperRewind,
    reading: &RecordReading,
) -> Option<Sha256Hex> {
    let positions: Vec<_> = params
        .anchors
        .iter()
        .map(|anchor| (anchor.run_id, anchor.sequence))
        .collect();
    digest_canonical_json(
        &serde_json::to_value((
            params.session_id,
            params.run_id,
            params.agent_id,
            &target.account,
            &target.root,
            &target.helper,
            &target.ancestors,
            positions,
            reading.agreed_anchor.as_ref().map(|anchor| anchor.sequence),
            &reading.missing_turn_openings,
        ))
        .ok()?,
    )
    .ok()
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
        steps.push((
            step.item.run_id,
            &step.item.provider_id,
            &step.item.server,
            step.prompt.as_ref().map(|prompt| &prompt.digest),
            &step.cut_before_turn,
            rows,
        ));
    }
    let agreement = agreement_proof(params, target, reading)?;
    digest_canonical_json(&serde_json::to_value((agreement, steps)).ok()?).ok()
}

impl UndoService {
    /// A disconnected control can still be using the provider. Wait for it
    /// before checking whether its grant needs a read-only reconciliation.
    pub async fn awaiting_helper(
        &self,
        request: RecoveryRequest,
    ) -> Result<Option<AcceptedRestore>, UndoError> {
        let _one = self.queue.undos.acquire(request.session_id).await;
        Ok(self
            .queue
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RestoreIdentity::awaiting_helper(
                    reader,
                    request.session_id,
                    &request.id,
                )?)
            })
            .await?)
    }

    /// A second preview never replaces a pending grant. Wake the same
    /// read-only comparison after the provider becomes reachable again.
    pub async fn check_helper_review(&self, request: RecoveryRequest) -> Result<(), UndoError> {
        if self.awaiting_helper(request).await?.is_some() {
            self.queue.interrupted_undo.notify_one();
            return Err(UndoError::HelperUnavailable(
                "Checking the previous Undo. You can keep the current conversation and files.",
            ));
        }
        Ok(())
    }

    /// Read just the verified captures of this helper, even with no local opener.
    pub async fn preview_helper(
        &self,
        helper: &HelperRestore,
        files: &CheckpointFiles,
    ) -> Result<SessionRestorePreviewResponse, UndoError> {
        let point = &helper.cut.point;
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
        let run = plan.cut.point.run_id;
        let session = plan.cut.point.session_id;
        if plan.cut.target.run_id != run
            || plan.cut.target.session_id != session
            || plan.params.run_id != run
            || plan.params.session_id != session
            || plan.params.binding_id != plan.cut.target.binding_id
            || plan.params.subagent_id.as_ref() != Some(&plan.cut.target.helper)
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
        if record_proof(&plan.params, &plan.cut.target, &reading).as_ref() != Some(&plan.cut.proof)
        {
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

    async fn cut_helper(
        &self,
        driver: &dyn ProviderDriver,
        identity: &RestoreIdentity,
        plan: &HelperRestore,
    ) -> Result<(), UndoError> {
        match driver
            .rewind_helper(plan.cut.target.clone(), true)
            .await
            .map_err(QueueError::from)?
        {
            HelperRewindResult::Applied => {}
            HelperRewindResult::Unavailable(reason) => {
                self.queue
                    .save_restore(identity.withdraw_helper(&plan.cut))
                    .await
                    .map_err(QueueError::from)?;
                return Err(UndoError::HelperUnavailable(reason));
            }
            HelperRewindResult::Available(_) => return Err(UndoError::Superseded),
        }
        let mut write = plan.write.clone();
        write.statements.extend(identity.confirm_helper(&plan.cut));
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
        Ok(())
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
            UndoSource::Control(_) => return Err(UndoError::Superseded),
        };
        if request.scope != SessionRestoreScope::ConversationAndFiles
            || request.resend.is_some()
            || request.restart_agreed.is_some()
            || request.stops != SessionRestoreStops::default()
            || !matches!(&request.target,
                SessionRestoreTarget::Snapshot { snapshot_id }
                    if snapshot_id.as_str() == identity.key.as_str())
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
        let cut = if let Some(saved) = recorded_cut(self, session, &identity.key).await? {
            saved
        } else {
            let plan = plan
                .filter(|plan| valid(&plan.cut.point))
                .ok_or(UndoError::Superseded)?;
            let (freeze, apply) = match files.prepare(&plan.cut.point, &identity).await {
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
            // A live guard and the immutable grant must both commit before
            // dispatch. Neither this reservation nor a lost reply is a cut.
            let mut reserve = plan.write.statements.clone();
            reserve.push(run_at_version_statement(&run, plan.live.run.version));
            reserve.push(identity.record(None));
            reserve.push(freeze.ok_or(UndoError::PendingCut)?);
            reserve.push(identity.stage_helper(&plan.cut));
            self.queue
                .writer
                .write(reserve)
                .await
                .map_err(QueueError::from)?;
            // Preparation holds temporary images until the durable plan owns
            // them. Both first publication and replay use that saved plan.
            drop(apply);
            let attempt = self.cut_helper(driver.as_ref(), &identity, &plan).await;
            if let Err(error) = attempt {
                // The daemon rechecks the stored grant under the question lock
                // even when the caller disconnected or the guard lost a race.
                self.queue.interrupted_undo.notify_one();
                if matches!(error, UndoError::HelperUnavailable(_)) {
                    return Err(error);
                }
                tracing::warn!(
                    %run,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "the helper undo needs confirmation"
                );
                return Err(UndoError::HelperUnavailable(
                    "Undo couldn’t be confirmed. The Sidekick’s files haven’t been restored.",
                ));
            }
            recorded_cut(self, session, &identity.key)
                .await?
                .filter(|cut| cut.checkpoint == plan.cut.point)
                .ok_or(UndoError::PendingCut)?
        };
        if !valid(&cut.checkpoint) || !cut.draft.is_empty() || cut.resend.is_some() {
            return Err(UndoError::PendingCut);
        }
        let (sequence, result) = match resume_helper_files(files, &identity, &cut).await {
            Err(UndoError::Unfinished(error)) if publication_unconfirmed(&error) => {
                sleep(RETRY_WAITS[0]).await;
                resume_helper_files(files, &identity, &cut).await?
            }
            result => result?,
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
    let resumed = files
        .resume(identity, Some(cut))
        .await
        .map_err(|error| {
            if let UndoError::Record(cause) = error {
                UndoError::Unfinished(Box::new(cause))
            } else {
                error
            }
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
