//! The settle of one session the recovery pass lists: the resume of its conversation where it had
//! work in progress, or none where the stop intent names it, then the settle of what the restart
//! left in it.

use std::collections::BTreeSet;
use std::error::Error;

use sidekicks_contracts::daemon::recovery::DaemonRecoveryHaltedRun;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::error_causes::{
    RecoveryOrigin, RecoveryTarget, read_provider_failure_words,
};
use sidekicks_provider::driver::session_control::{KeptRunTurns, KeptTurnsEnding};
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_session::interventions::store::InterruptedRequest;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::run::restart::read_has_own_stop;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::ownership::{SESSION_WRITES, writable};
use tokio_util::sync::CancellationToken;

use crate::divergence::RecoveryDecisionError;
use crate::restart_settle::LiveRunsEnd;
use crate::resumed_runs::ResumedRunsFinalizeError;
use crate::startup::{PassFailure, PassTally, StartupRecovery};

// How a session's resume ended for the runs it did not leave live: the runs it took, the
// provider's refusal the others end with, where it refused, and the turns the restart kept of the
// runs that end with no resume, which are ended on the provider.
#[derive(Default)]
struct SessionResume {
    resumed: BTreeSet<RunId>,
    refusal: Option<ResumeRefusal>,
    kept_turns: Vec<KeptRunTurns>,
}

// A resume the provider refused: what the runs' recovery needs and the provider's own words,
// where it gave any.
struct ResumeRefusal {
    recovery_condition: RecoveryCondition,
    provider_words: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

impl StartupRecovery {
    /// Resumes the session's conversation where it had work in progress, then settles what the
    /// restart left in it; a listed one takes calls again after, except one under the stop intent,
    /// whose runs end as the person's Stop ends them with no resume and which the pass lets take
    /// calls once it has dropped its name. Answers, for a session under the intent whose kept
    /// turns a driver took, the ending of that driver's work, which the name's drop waits for.
    /// Fails at the first step that fails.
    pub(super) async fn settle_session(
        &self,
        session_id: SessionId,
        is_under_stop: bool,
        hand_over: bool,
        interrupted: Option<&[InterruptedRequest]>,
        tally: &mut PassTally,
        stop: &CancellationToken,
    ) -> Result<Option<KeptTurnsEnding>, PassFailure> {
        if stop.is_cancelled() {
            return Err(PassFailure::Stopped);
        }
        let status = &self.deps.status;
        status.mark_session_settling(&session_id);
        // A late settle can race a transfer after the startup barrier has opened.
        let _hold = SESSION_WRITES.read(session_id).await;
        if !self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                writable(reader, session_id).map_err(PassFailure::from)
            })
            .await?
        {
            if !is_under_stop {
                status.mark_session_healthy(&session_id);
            }
            return Ok(None);
        }
        self.deps
            .restart_settle
            .settle_interrupted(session_id, interrupted, None)
            .await?;
        if hand_over && !is_under_stop {
            // Do not let a resume displace the only binding that can prove delivery.
            match self
                .deps
                .provider_sessions
                .reconcile_hand_over(session_id, None)
                .await
            {
                Ok(Some(run_id)) => status.mark_run_settled(&session_id, &run_id),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        error = &RedactedError::new(&*error) as &(dyn Error + 'static),
                        "the original recovery question still needs confirmation"
                    );
                }
            }
        }
        let resume = self
            .resume_session(session_id, is_under_stop, tally, stop)
            .await?;
        let end = if is_under_stop {
            LiveRunsEnd::AtStop
        } else {
            LiveRunsEnd::AfterRestart(
                resume
                    .refusal
                    .as_ref()
                    .and_then(|refusal| refusal.provider_words.as_ref()),
            )
        };
        let settled = self
            .deps
            .restart_settle
            .settle_live(session_id, &resume.resumed, end, None, Some(stop))
            .await?;
        let halted = status.halted_count(&session_id, &resume.resumed);
        tally.halted += halted;
        tally.restart.add(settled.tally);
        tally.restart.resumed -= halted;
        // The runs are settled; their turns end on the provider off the pass, which only waits
        // for the driver to hold the session, so no run reaches it before the work.
        let kept_turns_ending = if resume.kept_turns.is_empty() {
            None
        } else {
            match self
                .deps
                .provider_sessions
                .end_kept_turns(session_id, resume.kept_turns, stop.clone())
                .await
            {
                Ok(ending) => Some(ending),
                Err(failure) => {
                    tracing::warn!(
                        session_id = %session_id,
                        error = &RedactedError::new(&failure) as &(dyn Error + 'static),
                        "the turns a restart kept in a session not resumed could not be ended; \
                         they run on"
                    );
                    None
                }
            }
        };
        if let Some(refusal) = resume.refusal {
            for run_id in settled.failed_run_ids {
                status.mark_run_halted(
                    &session_id,
                    DaemonRecoveryHaltedRun {
                        run_id,
                        recovery_condition: refusal.recovery_condition,
                        failure_category: Some(RunFailureCategory::ProviderFailure),
                    },
                );
            }
        }
        self.deps
            .restart_settle
            .settle_ended(session_id, Some(stop))
            .await?;
        // The client's open questions came on requests the restart ended, so they are withdrawn
        // before the session takes calls.
        self.deps
            .questions
            .withdraw_tool_server_questions(session_id)
            .await?;
        if is_under_stop {
            return Ok(kept_turns_ending);
        }
        // Not under the intent, the session leaves its turns' end to the driver.
        status.mark_session_healthy(&session_id);
        Ok(None)
    }

    // Re-arms the session's runs in progress and resumes its conversation through the provider
    // sessions, which settle each run the resume names as the provider answers for it; a session
    // with no potentially live turn, or whose runs in progress each wait on a
    // pending stop of their own, is not opened, so no process is started for work the person
    // stopped, and neither is a session the stop intent names. Answers the runs the resume took, a
    // paused one among them staying paused, and the provider's refusal where it refused; a session
    // with no conversation to resume, or whose resume failed short of the provider's answer,
    // answers neither, and its runs are settled as before any resume. Where the session is not
    // opened for its runs in progress, it answers the kept turns of every one of them too.
    async fn resume_session(
        &self,
        session_id: SessionId,
        is_under_stop: bool,
        tally: &mut PassTally,
        stop: &CancellationToken,
    ) -> Result<SessionResume, PassFailure> {
        let rearmed = self
            .deps
            .restart_settle
            .rearm_live(session_id, is_under_stop, stop)
            .await?;
        let in_progress: Vec<RunId> = rearmed
            .in_progress
            .iter()
            .map(|live_run| live_run.run_id)
            .collect();
        if is_under_stop
            || in_progress
                .iter()
                .all(|run_id| rearmed.stopping.contains(run_id))
        {
            return Ok(SessionResume {
                kept_turns: self
                    .read_kept_turns(session_id, in_progress, is_under_stop)
                    .await?,
                ..SessionResume::default()
            });
        }
        if stop.is_cancelled() {
            return Err(PassFailure::Stopped);
        }
        let refusal = match self
            .deps
            .provider_sessions
            .resume_after_restart(session_id)
            .await
        {
            Ok(resumed) => {
                tally.bindings_restored += u64::from(resumed.is_binding_recorded);
                return Ok(SessionResume {
                    resumed: resumed
                        .named_run_ids
                        .into_iter()
                        .filter(|run_id| {
                            rearmed.paused_run_ids.contains(run_id)
                                || rearmed
                                    .in_progress
                                    .iter()
                                    .any(|live_run| live_run.run_id == *run_id)
                        })
                        .collect(),
                    refusal: None,
                    kept_turns: Vec::new(),
                });
            }
            Err(ProviderSessionError::ResumeRefused {
                recovery_condition,
                failure,
                provider_failure_detail,
                ..
            }) => {
                tracing::warn!(
                    session_id = %session_id,
                    failure,
                    "the provider refused to resume a session's conversation after the restart"
                );
                ResumeRefusal {
                    recovery_condition,
                    provider_words: provider_failure_detail,
                }
            }
            Err(ProviderSessionError::Driver(refused)) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = &RedactedError::new(&refused) as &(dyn Error + 'static),
                    "the driver failed to resume a session's conversation after the restart"
                );
                if let Some(notice) = refused.recovery_notice(
                    session_id,
                    RecoveryTarget::Lead,
                    RecoveryOrigin::Automatic,
                ) && let Err(error) = self
                    .deps
                    .provider_sessions
                    .append_notice(session_id, notice, Vec::new(), None)
                    .await
                {
                    tracing::warn!(
                        %session_id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "the resume refusal could not be posted"
                    );
                }
                ResumeRefusal {
                    recovery_condition: RecoveryCondition::RecoveryNeeded,
                    provider_words: read_provider_failure_words(&refused).cloned(),
                }
            }
            Err(ProviderSessionError::ResumedRuns { cause, .. })
                if matches!(
                    cause.downcast_ref::<ResumedRunsFinalizeError>(),
                    Some(ResumedRunsFinalizeError::Compare(
                        RecoveryDecisionError::Driver(_)
                    ))
                ) =>
            {
                tracing::warn!(
                    %session_id,
                    error = &RedactedError::new(cause.as_ref()) as &(dyn Error + 'static),
                    "the provider could not read or release its resumed conversation"
                );
                ResumeRefusal {
                    recovery_condition: RecoveryCondition::RecoveryNeeded,
                    provider_words: read_provider_failure_words(cause.as_ref()).cloned(),
                }
            }
            Err(ProviderSessionError::NoConversation { .. }) => {
                return Ok(SessionResume::default());
            }
            Err(failure) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = &RedactedError::new(&failure) as &(dyn Error + 'static),
                    "a session's conversation could not be resumed; its runs are settled as \
                     though none came back"
                );
                return Ok(SessionResume {
                    kept_turns: self.read_kept_turns(session_id, in_progress, false).await?,
                    ..SessionResume::default()
                });
            }
        };
        Ok(SessionResume {
            resumed: BTreeSet::new(),
            refusal: Some(refusal),
            kept_turns: self.read_kept_turns(session_id, in_progress, false).await?,
        })
    }

    // The turns the restart kept of `in_progress`, read before the settle ends the runs: each run's
    // open turns under the provider's ids, a run with none left out, and whether a stop ends it,
    // its own or, where `is_under_stop`, the person's Stop of the service.
    async fn read_kept_turns(
        &self,
        session_id: SessionId,
        in_progress: Vec<RunId>,
        is_under_stop: bool,
    ) -> Result<Vec<KeptRunTurns>, PassFailure> {
        if in_progress.is_empty() {
            return Ok(Vec::new());
        }
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| {
                let mut kept_turns = Vec::new();
                for run in RunStateReader::new(reader).list_live_run_resumes(&session_id)? {
                    if !in_progress.contains(&run.run_id) {
                        continue;
                    }
                    let is_for_stop = is_under_stop || read_has_own_stop(reader, &run.run_id)?;
                    let turn_ids: Vec<_> = run
                        .open_turns
                        .into_iter()
                        .filter_map(|turn| turn.provider_turn_id)
                        .collect();
                    if !turn_ids.is_empty() {
                        kept_turns.push(KeptRunTurns {
                            run_id: run.run_id,
                            subagent_id: run.subagent_id,
                            turn_ids,
                            is_for_stop,
                        });
                    }
                }
                Ok::<_, PassFailure>(kept_turns)
            })
            .await
    }
}
