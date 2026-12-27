//! Resume the lead's conversation on its provider and account. The cursor opens before the
//! driver can deliver output, and the binding is recorded after the resumed runs settle.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_provider::driver::run_control::ReattachHelpersParams;
use sidekicks_provider::driver::session_control::{
    ContinueReceipt, DriverResumeResult, ResumeSessionParams, ResumedRunAnswer,
};
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::left_conversations::LeftConversation;
use sidekicks_provider::runtime_binding::resume::{
    ResumeFunctionLegs, compose_resume_session_params,
};
use sidekicks_provider::runtime_binding::store::{
    RuntimeBinding, RuntimeBindingRelaunch, mint_runtime_binding_id,
};
use sidekicks_session::agent_tree::reattach::read_helpers_to_reattach;
use sidekicks_session::directory::provider_port::OpeningSource;
use sidekicks_session::idle_sleep::kept_schedules::read_session_schedules;
use sidekicks_session::idle_sleep::openings::{
    SessionProcessWaker, SessionStartTurn, take_start_turn,
};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::conversation_anchors::ConversationRuns;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::run::stored_leg::{read_lead_binding, read_lead_binding_on};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use crate::provider_session::account_starts::StartAccountHold;
use crate::provider_session::agent::LeadOpening;
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::held_run_continue::ContinuedWords;
use crate::provider_session::resumed_runs::ResumedRuns;
use crate::provider_session::{OpenedSession, ProviderSessions, close_unrecorded, posture_of};

/// A session's resume composed from its stored leg: the params its driver resumes it with, with no
/// function legs, the posture and git folder the resumed process runs at, and the legs a caller
/// that starts the process under its own binding opens for it.
pub struct ComposedResume {
    /// The params the session's driver resumes it with; they carry no function legs, so composing
    /// them opens no status leg, and a driver that asks the session directory for its legs, or a
    /// side question's copy, which runs under no binding of the session's, holds none.
    pub params: ResumeSessionParams,
    // The posture of the level the session stands at.
    execution_posture: ExecutionPosture,
    // The common git folder, absent for a plain project.
    git_folder: Option<FilesystemPath>,
    // Opens the function legs of a binding: called only by a relaunch that hands them to the
    // driver, since each call opens a status leg.
    function_legs_for: Arc<dyn Fn(&RuntimeBindingId) -> ResumeFunctionLegs + Send + Sync>,
}

/// What a session's resume brought back: the runs the provider answered for, each settled as it
/// answered before the resumed binding was recorded, and whether a binding was recorded for the
/// resumed process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResumedSession {
    /// The runs the resume named, lead and children alike, in the provider's order.
    pub named_run_ids: Vec<RunId>,
    /// Whether the resumed process runs under a binding recorded for it; a process already up
    /// answers on the binding that brought it up, and none is recorded.
    pub is_binding_recorded: bool,
    /// Whether the provider started no process because every run the resume named waits or
    /// stops, so no binding was recorded and the session stays unopened in this process.
    pub is_deferred: bool,
    continuation: ContinueOutcome,
}

/// The first continued helper may still be waiting for a sibling.
/// Only a hand actually sent to the provider can be given back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ContinueOutcome {
    /// No answers were handed off.
    #[default]
    Waiting,
    /// The provider did not take this hand.
    Returned,
    /// A dispatched input with its provider's evidence.
    Submitted(ContinueReceipt),
}

/// How the driver should bring back a session's conversation.
#[derive(Clone, Copy)]
pub(super) enum Relaunch<'a> {
    Resume,
    Restart(WriterRead),
    Continue(&'a ContinuedWords<'a>),
}

/// The lead's own stored conversation and its resume material for a driver or a side question.
pub struct StoredResume {
    /// The driver that owns the conversation, even if the lead moves after this read.
    pub driver: Arc<dyn ProviderDriver>,
    /// The binding of the session's newest conversation.
    pub binding_id: RuntimeBindingId,
    /// That conversation, composed as a resume of it is.
    pub resume: ResumeSessionParams,
}

impl ProviderSessions {
    /// Finds the lead's conversation on the open provider or, when cold, its committed provider.
    pub(super) async fn read_resume_source(
        &self,
        session_id: SessionId,
        opened: Option<ProviderId>,
    ) -> Result<Option<(SessionLead, RuntimeBinding)>, ProviderSessionError> {
        let source = read_lead_binding(
            &self.deps.pool,
            self.deps.read_damaged_from_sequence.as_ref(),
            session_id,
            opened,
            true,
        )
        .await?;
        Ok(source.and_then(|source| source.binding.map(|leg| (source.lead, leg))))
    }

    /// Composes the lead's conversation on its current provider, if any. A failed read or
    /// composition reaches the caller before a driver can resume or fork it.
    pub async fn read_stored_resume(
        &self,
        session_id: SessionId,
    ) -> Result<Option<StoredResume>, ProviderSessionError> {
        let Some((lead, leg)) = self.read_resume_source(session_id, None).await? else {
            return Ok(None);
        };
        let driver = self.deps.providers.lookup(&leg.provider_name)?;
        let ComposedResume { params, .. } = self
            .compose_resume(session_id, &leg, mint_runtime_binding_id(), lead)
            .await?;
        Ok(Some(StoredResume {
            driver,
            binding_id: leg.id,
            resume: params,
        }))
    }

    /// Composes a resume on the leg's account using the lead selected for that provider.
    /// Fails when the leg has no conversation or the opening, schedules or runs cannot be read.
    pub async fn compose_resume(
        &self,
        session_id: SessionId,
        leg: &RuntimeBinding,
        binding_id: RuntimeBindingId,
        lead: SessionLead,
    ) -> Result<ComposedResume, ProviderSessionError> {
        // Resolve the stored switches against this leg's account and current project.
        let mut opening = self
            .compose(
                session_id,
                Some(lead),
                leg.spawn_config.provider_account_id.clone(),
                OpeningSource::Stored(leg.spawn_config.tool_servers.clone()),
            )
            .await?;
        let execution_posture = posture_of(session_id, &opening)?;
        let agent_id = opening.create_params.agent_id;
        let (settings, kept_schedules, live_runs) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>((
                    LeadOpening::read(reader, session_id, agent_id)?,
                    read_session_schedules(reader, session_id)?,
                    RunStateReader::new(reader).list_live_run_resumes(&session_id)?,
                ))
            })
            .await?;
        settings.apply(self, &mut opening).await?;
        let mut params = compose_resume_session_params(
            session_id,
            opening.create_params.agent_id,
            leg,
            binding_id,
            opening.create_params.model,
            opening.create_params.larger_window,
            opening.create_params.effort,
            opening.create_params.mode,
            execution_posture.clone(),
            opening.create_params.options,
            opening.create_params.row_values,
            opening.create_params.callback_tools,
            opening.create_params.agent_pack,
            opening.create_params.agent_settings,
            opening.create_params.subagent_policy,
            opening.create_params.auto_compact_percent,
            kept_schedules,
            live_runs,
        )?;
        params.tool_servers = opening.create_params.tool_servers;
        params.output_speed = opening.create_params.output_speed;
        Ok(ComposedResume {
            params,
            execution_posture,
            git_folder: opening.git_folder,
            function_legs_for: opening.function_legs_for,
        })
    }

    /// Restarts a process that stayed down, unless the provider defers every run.
    /// Fails if the session cannot resume, its runs cannot settle or its binding cannot be stored.
    pub async fn restart(&self, session_id: SessionId) -> Result<(), ProviderSessionError> {
        self.relaunch_stored_leg(session_id, Relaunch::Restart(WriterRead::Launch), None)
            .await?;
        Ok(())
    }

    /// Resumes the lead once after daemon startup and settles the runs the provider names.
    /// An open session needs no work, and a failed resume or settlement reaches recovery.
    pub async fn resume_after_restart(
        &self,
        session_id: SessionId,
    ) -> Result<ResumedSession, ProviderSessionError> {
        self.relaunch_stored_leg(session_id, Relaunch::Resume, None)
            .await
    }

    /// Bring back only the committed conversation that owns the checkpoint. A cut
    /// cannot create a conversation, move the provider or bind an old run to a new leg.
    /// Fails if that conversation cannot be opened or its resume is deferred.
    pub(crate) async fn resume_for_cut(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), ProviderSessionError> {
        let resumed = self
            .relaunch_stored_leg(session_id, Relaunch::Resume, Some(run_id))
            .await?;
        if resumed.is_deferred {
            return Err(ProviderSessionError::NotOpen { session_id });
        }
        Ok(())
    }

    /// Continues the lead with its held answers and the words of the runs the person continued.
    /// A refusal leaves the answers for the next resume.
    pub(crate) async fn resume_after_answer(
        &self,
        session_id: SessionId,
        continued_words: &ContinuedWords<'_>,
    ) -> Result<ContinueOutcome, ProviderSessionError> {
        let resumed = self
            .relaunch_stored_leg(session_id, Relaunch::Continue(continued_words), None)
            .await?;
        Ok(resumed.continuation)
    }

    // A hand-over can have an open destination before it commits. Never wake that process
    // with the old lead's settings or start another process over it.
    pub(super) async fn read_start_source(
        &self,
        session_id: SessionId,
    ) -> Result<(SessionLead, RuntimeBinding), ProviderSessionError> {
        let (lead, leg) = self
            .read_resume_source(session_id, None)
            .await?
            .ok_or(ProviderSessionError::NoConversation { session_id })?;
        if self
            .lock_opened()
            .get(&session_id)
            .is_some_and(|opened| opened.provider != leg.provider_name)
        {
            return Err(DriverError::SessionTurnInFlight { session_id }.into());
        }
        Ok((lead, leg))
    }

    // A stored leg can move to another account during sign-in. Only relaunch the leg whose
    // account we hold, and release both holds before waiting for a different account.
    async fn relaunch_stored_leg(
        &self,
        session_id: SessionId,
        relaunch: Relaunch<'_>,
        cut: Option<RunId>,
    ) -> Result<ResumedSession, ProviderSessionError> {
        let mut account_hold: Option<StartAccountHold<'_>> = None;
        loop {
            let hold = self.hold_start(session_id).await?;
            // A restart or a continue must reach the driver even if this daemon opened it.
            if matches!(relaunch, Relaunch::Resume) {
                self.close_held_fork(session_id).await?;
                if cut.is_none() && self.is_opened(session_id) {
                    return Ok(ResumedSession::default());
                }
            }
            let (lead, leg) = if let Some(run) = cut {
                let bound =
                    session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
                let open = self.is_opened(session_id);
                let current = if open {
                    Some(
                        self.deps
                            .binding_cursors
                            .current_binding(&session_id)
                            .ok_or(ProviderSessionError::NotOpen { session_id })?,
                    )
                } else {
                    None
                };
                let source = self
                    .deps
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        let snapshot = reader.unchecked_transaction()?;
                        read_cut_source(&snapshot, session_id, bound, run, current.as_ref())?
                            .map(|(lead, leg, _)| (lead, leg))
                            .ok_or(ProviderSessionError::NoConversation { session_id })
                    })
                    .await?;
                if open {
                    self.require_writer(session_id, WriterRead::Current).await?;
                    self.check_reviewed(session_id, None).await?;
                    return Ok(ResumedSession::default());
                }
                source
            } else {
                self.read_start_source(session_id).await?
            };
            let account = &leg.spawn_config.provider_account_id;
            if account_hold
                .as_ref()
                .is_none_or(|held| !held.covers(&leg.provider_name, account))
            {
                drop(hold);
                drop(account_hold.take());
                account_hold = Some(
                    self.hold_start_account_free(
                        session_id,
                        leg.provider_name,
                        leg.spawn_config.provider_account_id,
                    )
                    .await?,
                );
                continue;
            }
            return match self.relaunch(session_id, leg, relaunch, lead).await {
                Err(failed) if matches!(relaunch, Relaunch::Continue(_)) => {
                    let failure = self.answer_failed_continue(session_id, failed).await;
                    // The transition still owns the hand. A late receipt may
                    // settle it as soon as we return to the caller.
                    if let Relaunch::Continue(words) = relaunch
                        && let Some(run) = words
                            .hand
                            .get()
                            .and_then(|hand| self.pending_continue(hand))
                    {
                        tracing::warn!(%session_id, %run, error = &failure as &(dyn std::error::Error + 'static),
                            "a held continuation remains unconfirmed after resume failed");
                        return Ok(ResumedSession {
                            continuation: ContinueOutcome::Submitted(ContinueReceipt::Unconfirmed(
                                run,
                            )),
                            ..ResumedSession::default()
                        });
                    }
                    Err(failure)
                }
                result => result,
            };
        }
    }

    /// Resumes under the caller's session and account holds. Records the opening only once
    /// the provider has taken the conversation and its runs have settled.
    pub(super) async fn relaunch(
        &self,
        session_id: SessionId,
        leg: RuntimeBinding,
        relaunch: Relaunch<'_>,
        lead: SessionLead,
    ) -> Result<ResumedSession, ProviderSessionError> {
        let read = match relaunch {
            Relaunch::Restart(read) => read,
            Relaunch::Resume | Relaunch::Continue(_) => WriterRead::Current,
        };
        if matches!(relaunch, Relaunch::Restart(_))
            && let Err(refusal) = self
                .deps
                .providers
                .check_capability(&leg.provider_name, DriverCapabilityFlag::Resume)
        {
            return Err(self
                .answer_failed_start(session_id, &leg.provider_name, refusal.into())
                .await);
        }
        let driver = match self.deps.providers.lookup(&leg.provider_name) {
            Ok(driver) => driver,
            Err(refusal) => {
                return Err(self
                    .answer_failed_start(session_id, &leg.provider_name, refusal.into())
                    .await);
            }
        };
        require_desktop_writer(session_id, self.prepare_leg(session_id, &leg, read).await?)?;
        self.check_reviewed(
            session_id,
            Some((&lead, &leg.spawn_config.provider_account_id)),
        )
        .await?;
        let minted_id = mint_runtime_binding_id();
        let ComposedResume {
            mut params,
            execution_posture,
            git_folder,
            function_legs_for,
        } = self
            .compose_resume(session_id, &leg, minted_id.clone(), lead)
            .await?;
        let continued_words = match relaunch {
            Relaunch::Continue(words) => Some(words),
            Relaunch::Resume | Relaunch::Restart(_) => None,
        };
        let mut claimed = self
            .claim_held_run_continue(
                session_id,
                &mut params.live_runs,
                &params.kept_schedules,
                continued_words,
            )
            .await?;
        if continued_words.is_some() && claimed.held_run_continue.is_none() {
            return Ok(ResumedSession::default());
        }
        let continued_lead_id = claimed
            .held_run_continue
            .as_ref()
            .map(|held_run_continue| held_run_continue.lead_run_id);
        params.held_run_continue = claimed.held_run_continue.take();
        // Status legs open only once the driver will run, so a continue that runs none opens none.
        params.on_mcp_server_status = function_legs_for(&minted_id).on_mcp_server_status;
        // The hold of the minted binding, kept until its record lands or this relaunch ends.
        let _unrecorded = match self
            .deps
            .binding_cursors
            .open_relaunch(session_id, &leg, minted_id.clone())
            .await
        {
            Ok(unrecorded) => unrecorded,
            Err(unopened) => {
                return Err(self
                    .release_marks_after(session_id, claimed.claims, unopened.into())
                    .await);
            }
        };
        if let Err(stopped) = self.refuse_stopping(session_id) {
            self.deps.binding_cursors.forget_binding(&minted_id);
            return Err(self
                .release_marks_after(session_id, claimed.claims, stopped)
                .await);
        }
        // Kept before the driver runs, so a give-back it sends before it answers finds them.
        if let Some(held) = params.held_run_continue.as_mut() {
            if let Some(words) = continued_words {
                words.hand.get_or_init(|| minted_id.clone());
            }
            self.hand_continue(&minted_id, session_id, held, claimed);
        }
        // Observe the transport without retaining the sender. An in-place
        // worker may disappear after it queued the input but before replying.
        let admission = params
            .held_run_continue
            .as_ref()
            .and_then(|held| held.dispatch.as_ref())
            .map(|dispatch| dispatch.admission());
        // The helpers live before the driver runs, read here because the settle of its answer may
        // record each one ended; a stop in progress is never revived.
        let live_helper_runs: Vec<RunId> = params
            .live_runs
            .iter()
            .filter(|run| {
                run.independent_owner.is_none() && run.subagent_id.is_some() && !run.is_stopping
            })
            .map(|run| run.run_id)
            .collect();
        let answered = match relaunch {
            Relaunch::Resume | Relaunch::Continue(_) => driver.resume_session(params).await,
            Relaunch::Restart(_) => driver.restart_session(params).await,
        };
        // A leg a failed follow left on a removed account has the follow asked again.
        if !matches!(
            answered,
            Ok(DriverResumeResult::Resumed { .. } | DriverResumeResult::Deferred { .. })
        ) {
            self.follow_if_leg_account_gone(&leg);
        }
        let answer = match answered {
            Ok(answer) => answer,
            Err(error) => {
                self.deps.binding_cursors.forget_binding(&minted_id);
                let unknown = admission.as_ref().map_or_else(
                    || continued_lead_id.is_some() && matches!(&error, DriverError::Unanswered(_)),
                    |progress| progress.is_queued(),
                );
                let failed = self
                    .answer_failed_start(session_id, &leg.provider_name, error.into())
                    .await;
                if unknown {
                    return Err(failed);
                }
                let claims = self.take_handed_continue(&minted_id);
                return Err(self.release_marks_after(session_id, claims, failed).await);
            }
        };
        // An adopted turn can still be waiting for a safe route. Only the
        // receipt from this relaunch establishes what happened to its input.
        let opening = matches!(
            &answer,
            DriverResumeResult::Resumed { binding_id, .. } if *binding_id == minted_id
        );
        let carried = match &answer {
            DriverResumeResult::Resumed {
                carried_continue, ..
            }
            | DriverResumeResult::Failed {
                carried_continue, ..
            } => *carried_continue,
            DriverResumeResult::Deferred { .. } => None,
        };
        let receipt = carried
            .filter(|answer| {
                let (ContinueReceipt::Delivered(run) | ContinueReceipt::Unconfirmed(run)) = answer;
                Some(*run) == continued_lead_id
            })
            .or_else(|| {
                continued_lead_id
                    .filter(|_| {
                        admission
                            .as_ref()
                            .is_some_and(|progress| progress.is_queued())
                    })
                    .map(ContinueReceipt::Unconfirmed)
            });
        let is_continue_carried = matches!(receipt, Some(ContinueReceipt::Delivered(_)));
        // A failure from here on, after the provider carried the continue, says so, since the lead
        // runs on with its answers.
        let after_carried = |failed: ProviderSessionError| {
            if is_continue_carried {
                ProviderSessionError::AfterCarriedContinue {
                    session_id,
                    failed: Box::new(failed),
                }
            } else {
                failed
            }
        };
        // Confirmed answers and kept words settle before the resumed runs.
        // An unresolved hand remains with the queue for an exact late echo.
        if is_continue_carried
            && let Err(cause) = self
                .confirm_continue(&minted_id, continued_words.map(|words| words.messages))
                .await
        {
            let failed = ProviderSessionError::ResumedRuns { session_id, cause };
            self.deps.binding_cursors.forget_binding(&minted_id);
            return Err(after_carried(if opening {
                close_unrecorded(driver.as_ref(), session_id, failed).await
            } else {
                failed
            }));
        }
        let (binding_id, resume_handle, spawned_version, runs, live_route, runs_settled) =
            match answer {
                DriverResumeResult::Resumed {
                    binding_id,
                    resume_handle,
                    spawned_version,
                    runs,
                    live_route,
                    runs_settled,
                    ..
                } => (
                    binding_id,
                    resume_handle,
                    spawned_version,
                    runs,
                    live_route,
                    runs_settled,
                ),
                DriverResumeResult::Failed {
                    recovery_condition,
                    failure,
                    provider_failure_detail,
                    ..
                } => {
                    self.deps.binding_cursors.forget_binding(&minted_id);
                    let refused = ProviderSessionError::ResumeRefused {
                        session_id,
                        provider: leg.provider_name,
                        recovery_condition,
                        failure,
                        provider_failure_detail,
                    };
                    if receipt.is_some() {
                        return Err(after_carried(refused));
                    }
                    let claims = self.take_handed_continue(&minted_id);
                    return Err(self.release_marks_after(session_id, claims, refused).await);
                }
                // An admission never meets this arm: with a live lead a send goes to that lead, a
                // queued lead is made only at the last lead's end, and the run being admitted is
                // itself named queued or starting, so the provider starts a process for it. Were one to
                // meet it anyway, the admission's binding refuses the unopened session before any
                // write.
                DriverResumeResult::Deferred { runs } => {
                    self.deps.binding_cursors.forget_binding(&minted_id);
                    // A deferral reached no process except where an in-place
                    // sender already crossed the transport boundary.
                    if receipt.is_none() {
                        self.release_marks(self.take_handed_continue(&minted_id))
                            .await
                            .map_err(|cause| ProviderSessionError::OrphanedAnswers {
                                session_id,
                                cause,
                            })?;
                    }
                    let named_run_ids = runs.iter().map(|run| run.run_id).collect();
                    // No process was started, so an untaken run has none to close.
                    self.take_resumed_runs(Arc::clone(&driver), session_id, runs, None)
                        .await?;
                    return Ok(ResumedSession {
                        named_run_ids,
                        is_binding_recorded: false,
                        is_deferred: true,
                        continuation: receipt
                            .map_or(ContinueOutcome::Returned, ContinueOutcome::Submitted),
                    });
                }
            };
        if receipt.is_none()
            && let Err(cause) = self
                .release_marks(self.take_handed_continue(&minted_id))
                .await
        {
            let unreleased = ProviderSessionError::OrphanedAnswers { session_id, cause };
            self.deps.binding_cursors.forget_binding(&minted_id);
            // A process this relaunch brought up is closed, as one whose runs were not taken is.
            return Err(if binding_id == minted_id {
                close_unrecorded(driver.as_ref(), session_id, unreleased).await
            } else {
                unreleased
            });
        }
        let named_run_ids = runs.iter().map(|run| run.run_id).collect();
        // Each run the resume named is settled before the binding is recorded, so none goes live
        // on the resumed process ahead of its settlement. A failure from here on gives nothing
        // back: a continue the lead did not take was given back above, and one it took reached it.
        let taken = if runs_settled {
            Ok(())
        } else {
            self.take_resumed_runs(
                Arc::clone(&driver),
                session_id,
                runs,
                Some(binding_id.clone()),
            )
            .await
        };
        let is_binding_recorded = binding_id == minted_id;
        if is_binding_recorded {
            if let Err(untaken) = taken {
                self.deps.binding_cursors.forget_binding(&minted_id);
                return Err(after_carried(
                    close_unrecorded(driver.as_ref(), session_id, untaken).await,
                ));
            }
            // A provider that continued the conversation in a new one left the old one behind.
            let left_conversations =
                LeftConversation::of_relaunch(session_id, &leg, resume_handle.as_str())
                    .into_iter()
                    .collect();
            let recorded = self
                .deps
                .binding_cursors
                .record_relaunch(RuntimeBindingRelaunch {
                    live_route,
                    predecessor_id: leg.id.clone(),
                    binding_id,
                    resume_handle: resume_handle.as_str().to_owned(),
                    spawned_version,
                    left_conversations,
                })
                .await;
            if let Err(unrecorded) = recorded {
                return Err(after_carried(
                    close_unrecorded(driver.as_ref(), session_id, unrecorded.into()).await,
                ));
            }
            self.reattach_helpers(driver.as_ref(), session_id, live_helper_runs)
                .await;
        } else {
            // A process already up answered on the binding that brought it up, which has its
            // cursor and its row, and whichever relaunch brought it up re-attached its helpers.
            self.deps.binding_cursors.forget_binding(&minted_id);
            taken.map_err(after_carried)?;
        }
        self.record_opened(
            session_id,
            OpenedSession {
                provider: leg.provider_name,
                execution_posture,
                git_folder,
            },
        );
        Ok(ResumedSession {
            named_run_ids,
            is_binding_recorded,
            is_deferred: false,
            continuation: match (continued_lead_id, receipt) {
                (_, Some(receipt)) => ContinueOutcome::Submitted(receipt),
                (Some(_), None) => ContinueOutcome::Returned,
                (None, None) => ContinueOutcome::Waiting,
            },
        })
    }

    // Hands `driver` the helpers of `session_id` whose runs `live_helper_runs` names, with their
    // ancestors, parents first, under the caller's transition lock; with none it reads and calls
    // nothing. A failed read or call is logged and the relaunch stands, since the settle already
    // recorded each helper as the provider answered for it.
    async fn reattach_helpers(
        &self,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        live_helper_runs: Vec<RunId>,
    ) {
        if live_helper_runs.is_empty() {
            return;
        }
        let reattached: Result<(), Box<dyn Error + Send + Sync>> = async {
            let helpers = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_helpers_to_reattach(reader, session_id, &live_helper_runs)
                        .map_err(Box::<dyn Error + Send + Sync>::from)
                })
                .await?;
            if !helpers.is_empty() {
                driver
                    .reattach_helpers(ReattachHelpersParams {
                        session_id,
                        helpers,
                    })
                    .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = reattached {
            tracing::warn!(
                session_id = %session_id,
                error = &*error as &(dyn Error + 'static),
                "the helpers live before the relaunch could not be re-attached"
            );
        }
    }

    // Hands the provider's answer for each run `session_id`'s resume named, with `driver`, which
    // resumed it, to the resumed runs' ingress, under the caller's transition lock.
    async fn take_resumed_runs(
        &self,
        driver: Arc<dyn ProviderDriver>,
        session_id: SessionId,
        runs: Vec<ResumedRunAnswer>,
        binding_id: Option<RuntimeBindingId>,
    ) -> Result<(), ProviderSessionError> {
        self.deps
            .resumed_runs
            .require_port()?
            .take_resumed_runs(
                driver,
                ResumedRuns {
                    session_id,
                    binding_id,
                    runs,
                },
            )
            .await
            .map_err(|cause| ProviderSessionError::ResumedRuns { session_id, cause })
    }

    // Take the account and any start turn before the transition lock. If a move changed the
    // account meanwhile, give both back before waiting on the new one.
    async fn wake(
        &self,
        session_id: SessionId,
        start_turn: Option<&dyn SessionStartTurn>,
    ) -> Result<SessionSleepState, ProviderSessionError> {
        let hold_account = || async {
            let Some((_, leg)) = self.read_resume_source(session_id, None).await? else {
                return Ok(None);
            };
            self.hold_start_account_free(
                session_id,
                leg.provider_name,
                leg.spawn_config.provider_account_id,
            )
            .await
            .map(Some)
        };
        loop {
            let account_hold = match start_turn {
                None => hold_account().await?,
                Some(turn) => {
                    let taken = take_start_turn(turn, hold_account, || {
                        ProviderSessionError::daemon_stopping(session_id)
                    })
                    .await?;
                    let Some(account_free) = taken else {
                        return Ok(SessionSleepState::Asleep);
                    };
                    account_free
                }
            };
            let _hold = self.hold_start(session_id).await?;
            let (lead, leg) = self.read_start_source(session_id).await?;
            self.refuse_stopping(session_id)?;
            if account_hold.as_ref().is_none_or(|held| {
                !held.covers(&leg.provider_name, &leg.spawn_config.provider_account_id)
            }) {
                if let Some(turn) = start_turn {
                    turn.pass_on();
                }
                continue;
            }
            if self.is_opened(session_id) {
                let driver = self.deps.providers.lookup(&leg.provider_name)?;
                require_desktop_writer(
                    session_id,
                    self.prepare_leg(session_id, &leg, WriterRead::Current)
                        .await?,
                )?;
                return Ok(driver.wake_session(session_id).await?);
            }
            let resumed = self
                .relaunch(session_id, leg, Relaunch::Resume, lead)
                .await?;
            return Ok(if resumed.is_deferred {
                SessionSleepState::Asleep
            } else {
                SessionSleepState::Awake
            });
        }
    }
}

impl SessionProcessWaker for ProviderSessions {
    fn wake_process<'a>(
        &'a self,
        session_id: SessionId,
        start_turn: Option<&'a dyn SessionStartTurn>,
    ) -> BoxFuture<'a, Result<SessionSleepState, Box<dyn Error + Send + Sync>>> {
        async move { self.wake(session_id, start_turn).await.map_err(Into::into) }.boxed()
    }
}

/// The committed lead and branch owning a cut, including earlier runs in the same
/// conversation. A different provider or fresh hand-over owns none of those runs.
/// Returns None for a missing or unrelated leg and fails on unreadable history.
pub(crate) fn read_cut_source(
    reader: &Connection,
    session_id: SessionId,
    bound: i64,
    run: RunId,
    current: Option<&RuntimeBindingId>,
) -> rusqlite::Result<Option<(SessionLead, RuntimeBinding, ConversationRuns)>> {
    let Some(source) = read_lead_binding_on(reader, &session_id, bound, None, true)? else {
        return Ok(None);
    };
    let Some(leg) = source.binding else {
        return Ok(None);
    };
    if current.is_some_and(|id| id != &leg.id) {
        return Ok(None);
    }
    let owners = ConversationRuns::lead(reader, session_id, &leg.id, bound - 1)?;
    Ok(owners.contains(run).then_some((source.lead, leg, owners)))
}
