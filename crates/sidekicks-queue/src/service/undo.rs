//! The run queue as an undo uses it: the hold on a session's lead while the undo stops its work,
//! cuts its conversation and puts its files back; the cut, asked of the provider outside every lock
//! and recorded as one rollback write of every run it reaches with the caller's companions, fenced
//! on the session's live binding, a fork the provider cut onto recorded in that write as that
//! binding's relaunch once the fence opened its cursor; and the release, which sends the edited
//! message ahead of every send held meanwhile and opens the lead's next turn with it. The order an
//! undo runs these in, with its stops and the lead's interrupt between, is `order`'s.

use std::sync::{Arc, Weak};

use sidekicks_contracts::event::envelope::SourcePosition;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::event_cursor::SessionEventCursorUnresolvable;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreResend, SessionRestoreTarget,
};
use sidekicks_contracts::transcript::turn_attribution::RUN_START_POSITION;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::rewind::{
    ForkedBinding, RewindConversationResult, RewindTargetAsk, RewindTargetPresence,
};
use sidekicks_provider::left_conversations::{
    LeftConversation, compose_fork_left_conversation_insert,
};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::store::{
    RuntimeBinding, RuntimeBindingRelaunch, RuntimeBindingStoreError, compose_relaunch_statements,
};
use sidekicks_session::checkpoints::resends::{compose_resend_statement, returned_draft};
use sidekicks_session::checkpoints::restore_cuts::{record_cursor_statement, record_cut_statement};
use sidekicks_session::checkpoints::store::kept::{CheckpointReadError, read_checkpoint};
use sidekicks_session::checkpoints::store::{Checkpoint, CheckpointBoundary};
use sidekicks_session::run::binding_cursors::RunBindingCursorError;
use sidekicks_session::run::conversation_anchors::{ActivePrompts, ConversationAnchorsReadError};
use sidekicks_session::run::engine::undo::{
    RollbackCheckError, RollbackCompanionCheck, RollbackCompanions, RunCut, RunRollback,
    check_rollback,
};
use sidekicks_session::run::epochs::{ConfirmedCut, EpochCursorError};
use sidekicks_session::run::superseded::StoredRollbackMismatchError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::read::{SessionEventReads, session_read_bound};
use tokio::sync::watch;

use self::reach::cut_messages::read_cut_messages;
use self::reach::{AskedMessage, CutMessage, ReachRead, UndoReach};
use super::RunQueue;
use crate::delivery::LeadHoldId;
use crate::error::QueueError;
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::resume::read_cut_source;

pub mod order;
pub(crate) mod reach;
pub(crate) mod refused_turn;
mod release;

/// One undo's hold on a session's lead, from [`RunQueue::hold_for_undo`]: the cut borrows it and
/// [`RunQueue::release_undo_hold`] consumes it, so a hold is let go once. A hold dropped
/// unreleased, its undo canceled or failed, is let go on a task of the queue's own, as a release
/// with no edit; dropped off the runtime, it is let go in place, without the session's lock, and
/// opens and resumes nothing.
#[must_use = "a session held for an undo is handed nothing until the hold is released"]
#[derive(Debug)]
pub struct UndoHold {
    session_id: SessionId,
    undo_key: ClientUuid,
    // Its own among the session's holds, so a retry under the same key holds apart from it.
    hold_id: LeadHoldId,
    // The queue the drop lets the hold go through; empty once a release took the hold.
    queue: Weak<RunQueue>,
    // Whether the person agreed to restart the provider at the message, for a cut it cannot make
    // in place.
    is_restart_agreed: bool,
    // Only ordinary Undo persists the cut messages. Stop returns its prompt directly.
    return_draft: bool,
}

/// What a conversation cut did.
#[derive(Debug)]
pub enum ConversationCut {
    /// The provider cut the conversation; every run it reached is rolled back and the cut fenced,
    /// and a fork it cut onto is recorded as the session's binding.
    Applied {
        /// The rollbacks written, the reach's run first, then each later run oldest first.
        rollbacks: Vec<RunRollback>,
        /// Where the cut went back to and the person's messages it took back, as read under the
        /// hold, for the draft; boxed, since it is most of the cut's size.
        reach: Box<UndoReach>,
        /// What the release resends: the edit composed over the messages `reach` resends.
        resend: Option<SessionRestoreResend>,
    },
    /// The provider refused an in-place cut and can restart at the message with consent.
    RestartRequired,
    /// The provider took a fallback instead; nothing was written.
    Degraded {
        /// The fallback it took.
        fallback_action: Option<String>,
    },
}

/// Whether an undo's cut asks the provider, or records a cut the provider already made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderCut {
    /// The provider's conversation still holds the point, so the provider is asked to cut it.
    ToMake,
    /// The provider still holds the message, but cutting it may require a restart.
    BeforeCompaction,
    /// The provider's conversation already ends before the point, as its own record read: only
    /// the rollback and the key's record are written.
    AlreadyMade,
}

/// Why a conversation cut was not made or not recorded. Every refusal but [`Fence`] writes nothing
/// and drops the companions, and each is answered before the provider is asked, the companions'
/// check among them, except [`Unrecorded`], [`ForkUnrecorded`], a [`CutPastPoint`] read once the
/// provider refused the cut for a message it does not hold, and a [`Queue`] that carries the
/// provider's own failure of the cut.
///
/// [`CutPastPoint`]: ConversationCutError::CutPastPoint
/// [`Unrecorded`]: ConversationCutError::Unrecorded
/// [`Fence`]: ConversationCutError::Fence
/// [`ForkUnrecorded`]: ConversationCutError::ForkUnrecorded
/// [`Queue`]: ConversationCutError::Queue
#[derive(Debug, thiserror::Error)]
pub enum ConversationCutError {
    /// The target names no checkpoint of the session, or a message cursor naming no place in its
    /// log.
    #[error("the undo's point names no checkpoint of the session")]
    NoCheckpoint {
        /// The cursor's refusal, for a message cursor that names no place.
        #[source]
        source: Option<SessionEventCursorUnresolvable>,
    },
    /// The log no longer has a readable event at the checkpoint.
    #[error("The undo point is in damaged history")]
    Damaged,
    /// The driver could not find the message in its conversation.
    #[error("{0}")]
    MessageMissing(&'static str),
    /// The driver could not find its conversation file.
    #[error("{0}")]
    FileGone(&'static str),
    /// A later undo cut the conversation back past the checkpoint's message, so there is nothing
    /// of it to cut.
    #[error("the undo's point lies in history a later undo cut away")]
    Superseded,
    /// A stored rollback of the checkpoint's run does not match its contract.
    #[error(transparent)]
    Rollback(StoredRollbackMismatchError),
    /// The person's message the cut goes back to, or one it takes back, does not read as one sent
    /// through the queue, so the provider knows no id for it and no queue item holds its words;
    /// or the turn a steer joined holds no checkpoint of its start where the cut lands only at
    /// turns.
    #[error("the message the undo goes back to was not sent through the queue")]
    MessageNotQueued,
    /// A run the cut reaches holds a turn with no end; the turn must end before the cut.
    #[error("run {run_id} holds a turn with no end, so the conversation is not cut")]
    TurnOpen {
        /// The run.
        run_id: RunId,
    },
    /// A companion statement would refuse the rollback's write, as the companions' check read it.
    #[error("companion statement {companion_index} of the rollback would refuse it")]
    CompanionRefused {
        /// The statement's position among the companions.
        companion_index: usize,
    },
    /// The provider's conversation no longer holds the reach's message nor the person's message
    /// just before it: a cut took it back past the undo's point, so nothing is recorded.
    #[error("the conversation was cut back past the undo's point")]
    CutPastPoint,
    /// The session runs on no binding whose run the cut reaches, so the cut has nothing to fence.
    #[error("the session has no live provider binding the cut reaches")]
    NoLiveBinding,
    /// A cut in place's rollbacks are written but its fence on the session's binding was refused:
    /// the binding's cursor moved on meanwhile.
    #[error("the conversation cut was recorded but not fenced")]
    Fence(#[source] EpochCursorError),
    /// The provider cut the conversation but the store did not record the rollback: its write
    /// failed, or a condition the check read before the cut moved before the write, so the store
    /// holds no rollback of turns the provider no longer has.
    #[error("the provider cut the conversation, but the store recorded no rollback")]
    Unrecorded(#[source] QueueError),
    /// The provider cut onto a fork the daemon could not take up: the store refused its handle,
    /// its fence was refused, or the rollback's write was refused and the fork's close failed. No
    /// rollback and no row were written, and the fork's process is closed, or the error says it
    /// could not be.
    #[error("the provider cut the conversation onto a fork the daemon could not take up")]
    ForkUnrecorded(#[source] ProviderSessionError),
    /// A read or the provider's cut failed, writing nothing.
    #[error(transparent)]
    Queue(#[from] QueueError),
}

// What the cut of a reach writes, read before the provider is asked.
struct CutReach {
    // The person's messages the cut takes back, read again under the hold, so a member of the
    // pressed message's group that landed since goes with the group's words.
    cut_messages: Vec<CutMessage>,
    // The reach's run, cut at the position before the reach's.
    cut: RunCut,
    // The session's later lead runs, each cut whole.
    later_cuts: Vec<RunCut>,
    // The binding the session runs on now and the point its run is cut at.
    binding: RuntimeBinding,
    binding_point: SourcePosition,
    // Only a restart can replace the physical prompts retained before the cut.
    prompts: ActivePrompts,
}

impl RunQueue {
    /// Holds the lead of `session_id` for the undo `undo_key`: from now nothing of the session is
    /// handed, started or continued until the hold's release, a hand already inside its driver
    /// call is waited out, and then, with the session's queue lock let go, a compaction inside its
    /// provider calls. A send meanwhile is recorded and waits.
    pub async fn hold_for_undo(&self, session_id: SessionId, undo_key: ClientUuid) -> UndoHold {
        let hold = self.session_lock.hold_session(session_id).await;
        // Made before the hold goes in, with no await between, so a hold canceled while it waits
        // out a hand in flight still lets itself go.
        let hold_id = self.delivery.mint_lead_hold_id();
        let undo_hold = UndoHold {
            session_id,
            undo_key,
            hold_id,
            queue: self.this.clone(),
            is_restart_agreed: false,
            return_draft: false,
        };
        let compactions = self.delivery.hold_lead(&hold, hold_id).await;
        // The lead hold keeps every send and start back, so the queue lock is let go before the
        // wait for a compaction's provider calls, which may run long.
        drop(hold);
        compactions.wait_out().await;
        undo_hold
    }

    /// Checks the target before stopping anything. A missing source refuses the whole undo.
    /// A driver that checks the cut itself confirms a prior cut only after an in-place refusal.
    pub async fn read_provider_cut(
        &self,
        session_id: SessionId,
        reach: &ReachRead,
    ) -> Result<ProviderCut, ConversationCutError> {
        let binding_id = self
            .provider_sessions
            .binding_cursors()
            .current_binding(&session_id)
            .ok_or(ConversationCutError::NoLiveBinding)?;
        let run = reach.reach.checkpoint.run_id;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let binding_id = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction().map_err(QueueError::from)?;
                read_cut_source(&snapshot, session_id, bound, run, Some(&binding_id))
                    .map_err(QueueError::from)?
                    .map(|(_, leg, _)| leg.id)
                    .ok_or(ConversationCutError::NoLiveBinding)
            })
            .await?;
        self.ask_provider_cut(session_id, binding_id, reach, true)
            .await
    }

    // Whether the provider's own record on `binding_id` shows the cut before `reach` already
    // made, as `read_provider_cut` says, the message before the reach read only once the reach's
    // own reads cut away. Fails as `read_provider_cut` does but for `NoLiveBinding`.
    async fn ask_provider_cut(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        reach: &ReachRead,
        before_cut: bool,
    ) -> Result<ProviderCut, ConversationCutError> {
        let (driver, target) = reach.provider();
        let read = |message: &AskedMessage| {
            // A read cuts nothing, so it restarts nothing.
            driver.read_rewind_target(message.rewind_params(session_id, &binding_id, None))
        };
        let presence = read(target).await.map_err(QueueError::from)?;
        match presence {
            RewindTargetPresence::Held | RewindTargetPresence::UnconfirmedCut => {
                return Ok(ProviderCut::ToMake);
            }
            RewindTargetPresence::MessageMissing(reason) => {
                return Err(ConversationCutError::MessageMissing(reason));
            }
            RewindTargetPresence::FileGone(reason) => {
                return Err(ConversationCutError::FileGone(reason));
            }
            RewindTargetPresence::BeforeCompaction => return Ok(ProviderCut::BeforeCompaction),
            RewindTargetPresence::CutAway
                if target.boundary
                    != sidekicks_provider::driver::rewind::RewindBoundary::BeforeMessage =>
            {
                return Ok(ProviderCut::AlreadyMade);
            }
            RewindTargetPresence::CutAway
                if before_cut && driver.rewind_target_ask() == RewindTargetAsk::AfterRefusal =>
            {
                return Ok(ProviderCut::ToMake);
            }
            RewindTargetPresence::CutAway => {}
        }
        let Some(before) = self.read_message_before(session_id, reach).await? else {
            return Ok(ProviderCut::AlreadyMade);
        };
        match read(&before).await.map_err(QueueError::from)? {
            RewindTargetPresence::Held | RewindTargetPresence::BeforeCompaction => {
                Ok(ProviderCut::AlreadyMade)
            }
            RewindTargetPresence::FileGone(reason) => Err(ConversationCutError::FileGone(reason)),
            RewindTargetPresence::MessageMissing(reason) => {
                Err(ConversationCutError::MessageMissing(reason))
            }
            // Read on a record the cut behind the reach's answer brought up to the provider's.
            RewindTargetPresence::CutAway | RewindTargetPresence::UnconfirmedCut => {
                Err(ConversationCutError::CutPastPoint)
            }
        }
    }

    /// Cuts the held session's conversation before the person's message `reach`, read with the
    /// conversation in scope, is asked before, as the provider of the reach's run does it, outside
    /// every lock, or, for a cut `provider_cut` says the provider already made, records it with no
    /// cut asked, once the driver brought its own record to it. A cut the provider refuses for a
    /// message its live conversation does not hold is recorded as one it already made where its
    /// record shows that, as `read_provider_cut` reads it, and is answered as the fallback the
    /// refusal names where not. The cut lands before that message, or, for one
    /// whose landing names a group the cut takes it with, before the group's first message. Once
    /// the provider applied it, one write records an `agent.run.rolledBack` of that run at the
    /// position before the reach's and of each later lead run at its start, with `companions` and
    /// the cut under the undo's key, with `resend`, which a retry under the key sends, committing
    /// in it. A cut in place is then fenced on the session's live binding; a fork the provider cut
    /// onto is fenced before the write and recorded in it as a conversation the binding left and as
    /// that binding's relaunch, so a refused write leaves neither the rollback nor the fork's row.
    /// The hold stays. A turn opening on the session that meets the write in progress opens once
    /// the write has ended. Refuses as [`ConversationCutError`] says before the provider is asked,
    /// a reach a later cut took meanwhile, an open turn among the runs it reaches and a companion
    /// its check refuses included; a provider's fallback or failure writes nothing, a write the
    /// store does not record once the provider cut answers [`ConversationCutError::Unrecorded`],
    /// and a fork whose handle, fence or write is refused is closed and answers
    /// [`ConversationCutError::Unrecorded`] or [`ConversationCutError::ForkUnrecorded`], the
    /// session left on the binding it was cut on, unfrozen, the fork's cursor and process
    /// forgotten, a fork whose close failed held until a later close of it succeeds.
    pub async fn cut_conversation(
        &self,
        hold: &UndoHold,
        reach: &ReachRead,
        companions: RollbackCompanions,
        provider_cut: ProviderCut,
        edited: Option<&SessionRestoreResend>,
    ) -> Result<ConversationCut, ConversationCutError> {
        self.cut_and_record(
            hold.session_id,
            Some(hold),
            reach,
            companions,
            provider_cut,
            edited,
        )
        .await
    }

    // An undo's hold supplies both its recording key and the person's restart agreement.
    // An automatic cut of a refused turn has neither.
    async fn cut_and_record(
        &self,
        session_id: SessionId,
        undo: Option<&UndoHold>,
        reach: &ReachRead,
        companions: RollbackCompanions,
        mut provider_cut: ProviderCut,
        edited: Option<&SessionRestoreResend>,
    ) -> Result<ConversationCut, ConversationCutError> {
        let undo_key = undo.map(|hold| &hold.undo_key);
        let is_restart_agreed = undo.is_some_and(|hold| hold.is_restart_agreed);
        let binding_id = self
            .provider_sessions
            .binding_cursors()
            .current_binding(&session_id)
            .ok_or(ConversationCutError::NoLiveBinding)?;
        let cut_reach = self
            .read_cut_reach(
                session_id,
                reach,
                binding_id,
                &companions.check,
                is_restart_agreed && provider_cut != ProviderCut::AlreadyMade,
            )
            .await?;
        let (driver, target) = reach.provider();
        let driver = Arc::clone(driver);
        self.admission.require_writer(session_id).await?;
        let (fence, restart) = watch::channel(false);
        let rewind = target.rewind_params(
            session_id,
            &cut_reach.binding.id,
            is_restart_agreed.then_some(restart),
        );
        let mut fork = None;
        if provider_cut != ProviderCut::AlreadyMade {
            // The draft's words come from the daemon's own queue items, never the provider's.
            match driver
                .rewind_conversation(rewind.clone())
                .await
                .map_err(QueueError::from)?
            {
                RewindConversationResult::Applied { fork: forked } => fork = forked,
                RewindConversationResult::MessageMissing(reason) => {
                    return Err(ConversationCutError::MessageMissing(reason));
                }
                RewindConversationResult::FileGone(reason) => {
                    return Err(ConversationCutError::FileGone(reason));
                }
                RewindConversationResult::Degraded { fallback_action } => {
                    return Ok(ConversationCut::Degraded { fallback_action });
                }
                // The provider changed nothing: its record tells a cut it already made from a
                // message it holds where its cut does not find it.
                RewindConversationResult::TargetNotHeld {
                    fallback_action,
                    can_restart_at_message,
                } => {
                    provider_cut = self
                        .ask_provider_cut(session_id, rewind.binding_id.clone(), reach, false)
                        .await?;
                    if provider_cut != ProviderCut::AlreadyMade {
                        if can_restart_at_message && !is_restart_agreed && undo_key.is_some() {
                            return Ok(ConversationCut::RestartRequired);
                        }
                        return Ok(ConversationCut::Degraded { fallback_action });
                    }
                }
            }
        }
        // A cut the provider already made was made in place on the binding the session runs on.
        if provider_cut == ProviderCut::AlreadyMade {
            self.admission.require_writer(session_id).await?;
            driver
                .adopt_conversation_rewind(rewind)
                .await
                .map_err(QueueError::from)?;
        }
        let cut_reach_messages = UndoReach {
            cut_messages: cut_reach.cut_messages,
            ..reach.reach.clone()
        };
        let resend = edited.map(|edited| cut_reach_messages.resend_with(edited.clone()));
        // Pushed after the caller's statements, so each keeps the index its check names.
        let mut companion_write = companions.write;
        // A retry under the undo's key reads the cut as applied and never cuts again, and a
        // restart puts back the resend as the cut composed it.
        if let Some(undo_key) = undo_key {
            let draft = cut_reach_messages.draft();
            companion_write.statements.push(record_cut_statement(
                session_id,
                undo_key,
                &reach.reach.checkpoint,
                &draft,
                resend.as_ref(),
            ));
            if let Some(resend) = &resend {
                companion_write
                    .statements
                    .push(compose_resend_statement(session_id, undo_key, resend));
            } else if undo.is_some_and(|hold| hold.return_draft) {
                companion_write.statements.extend(returned_draft(
                    session_id,
                    &draft,
                    &WireInstant::now(),
                ));
            }
        }
        // A fork is taken up in the rollback's own write: the conversation the session left for it
        // and the fork's binding row, so a refused write leaves no rollback and no row behind.
        if let Some(fork) = &fork {
            match compose_fork_statements(session_id, &cut_reach.binding, fork) {
                Ok(statements) => companion_write.statements.extend(statements),
                Err(refused) => {
                    drop(fence);
                    return Err(self
                        .close_untaken_fork(driver, session_id, refused.into())
                        .await);
                }
            }
            companion_write
                .statements
                .extend(cut_reach.prompts.remap(session_id, &fork.prompts));
        }
        // A turn opening that meets this mark waits for the write to end, so it cannot refuse the
        // rollback; one already past its check can, and the write then answers `Unrecorded`.
        let undo_write = self.engine.mark_undo_write(session_id);
        let queue_hold = self.session_lock.hold_session(session_id).await;
        let append_hold = SESSION_APPEND_LOCK.acquire(session_id).await;
        let binding_cursors = self.provider_sessions.binding_cursors();
        let source_binding_id = cut_reach.binding.id.clone();
        // The fork's cursor opens before the write that records its row, under both holds, so no
        // delivery meets the fork's binding with a row and no cursor.
        if let Some(fork) = &fork
            && let Err(refused) = binding_cursors.fence_cut(ConfirmedCut::ForkRestart {
                binding_id: source_binding_id.clone(),
                point: cut_reach.binding_point,
                new_binding_id: fork.binding_id.clone(),
            })
        {
            drop(fence);
            drop(undo_write);
            drop(append_hold);
            drop(queue_hold);
            return Err(self
                .close_untaken_fork(driver, session_id, RunBindingCursorError::from(refused))
                .await);
        }
        let written = self
            .engine
            .roll_back(
                cut_reach.cut,
                cut_reach.later_cuts,
                companion_write,
                &append_hold,
            )
            .await;
        drop(undo_write);
        let rollbacks = match written {
            Ok(rollbacks) => rollbacks,
            Err(error) => {
                let error = QueueError::from(error);
                tracing::error!(
                    session_id = %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "the provider cut the session's conversation, but its rollback was not recorded"
                );
                // The source conversation was never cut, so a retry cuts it once the fork goes;
                // the session carries on from the binding it was cut on, unfrozen.
                if let Some(fork) = &fork {
                    drop(fence);
                    binding_cursors.lift_fork_fence(&source_binding_id);
                    binding_cursors.forget_binding(&fork.binding_id);
                    drop(append_hold);
                    drop(queue_hold);
                    if let Err(closed) = self
                        .provider_sessions
                        .close_unrecorded_fork(driver, session_id)
                        .await
                    {
                        return Err(ConversationCutError::ForkUnrecorded(
                            ProviderSessionError::UnclosedFork { session_id, closed },
                        ));
                    }
                }
                return Err(ConversationCutError::Unrecorded(error));
            }
        };
        let fenced = if fork.is_some() {
            fence.send_replace(true);
            Ok(())
        } else {
            binding_cursors.fence_cut(ConfirmedCut::InPlace {
                binding_id: source_binding_id,
                point: cut_reach.binding_point,
            })
        };
        // Rollback is already durable. Losing this second acknowledgement can
        // only return the edit to the draft, never authorize it on recovery.
        let mut resend = resend;
        if let Some(key) = undo_key
            && resend.is_some()
        {
            let result = fenced
                .as_ref()
                .copied()
                .map_err(|error| SessionRestoreFailure {
                    code: RefusalCode::SessionRestoreFailed,
                    reason: NonEmptyText::new(error.to_string())
                        .expect("a cursor error names its cause"),
                });
            let write = record_cursor_statement(session_id, key, &result);
            if let Err(error) = self.save_restore(write).await {
                tracing::warn!(%session_id, error = &error as &(dyn std::error::Error + 'static),
                    "could not record the conversation cursor for the edited message");
                resend = None;
            }
        }
        fenced.map_err(ConversationCutError::Fence)?;
        Ok(ConversationCut::Applied {
            rollbacks,
            reach: Box::new(cut_reach_messages),
            resend,
        })
    }

    // Closes the fork `driver` cut `session_id` onto, which no write recorded, and answers
    // `ForkUnrecorded` with `unrecorded`, or with the close's failure beside it where the fork
    // still runs. The caller holds no lock the driver's close appends under, since a driver's close
    // may append the closed runs' ends under the session's append lock.
    async fn close_untaken_fork(
        &self,
        driver: Arc<dyn ProviderDriver>,
        session_id: SessionId,
        unrecorded: RunBindingCursorError,
    ) -> ConversationCutError {
        let unrecorded = ProviderSessionError::from(unrecorded);
        let error = match self
            .provider_sessions
            .close_unrecorded_fork(driver, session_id)
            .await
        {
            Ok(()) => unrecorded,
            Err(closed) => ProviderSessionError::UnrecordedNotClosed {
                session_id,
                recorded: Box::new(unrecorded),
                closed,
            },
        };
        tracing::error!(
            session_id = %session_id,
            error = &error as &(dyn std::error::Error + 'static),
            "the provider cut the session's conversation onto a fork the daemon could not take up"
        );
        ConversationCutError::ForkUnrecorded(error)
    }

    // Reads what the cut of the session's conversation before `reach` writes, `binding_id` being
    // the binding the session runs on now, and checks in the same read that no later cut took the
    // reach meanwhile and every condition the rollback refuses on, the companions' `check` among
    // them; a refusal answers as the cut's. Of the reach it reads again only the person's messages
    // the cut takes back, with the members of the pressed message's group that landed since.
    async fn read_cut_reach(
        &self,
        session_id: SessionId,
        reach: &ReachRead,
        binding_id: RuntimeBindingId,
        check: &RollbackCompanionCheck,
        may_restart: bool,
    ) -> Result<CutReach, ConversationCutError> {
        let checkpoint = reach.reach.checkpoint.clone();
        let later_run_ids = reach.later_run_ids.clone();
        let pressed_group = reach.pressed_group.clone();
        let check = Arc::clone(check);
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        let length = if may_restart {
            ReadLength::Long
        } else {
            ReadLength::Short
        };
        self.pool
            .read(length, move |reader| {
                let kept = read_checkpoint(
                    reader,
                    &*read_damaged_from_sequence,
                    session_id,
                    &SessionRestoreTarget::Snapshot {
                        snapshot_id: checkpoint.checkpoint_id.clone(),
                    },
                );
                match kept {
                    Ok(Some(_)) => {}
                    Ok(None) if checkpoint.boundary == CheckpointBoundary::Start => {}
                    Ok(None) => return Err(ConversationCutError::NoCheckpoint { source: None }),
                    Err(CheckpointReadError::Superseded { .. }) => {
                        return Err(ConversationCutError::Superseded);
                    }
                    Err(CheckpointReadError::CursorUnresolvable(source)) => {
                        return Err(ConversationCutError::NoCheckpoint {
                            source: Some(source),
                        });
                    }
                    Err(CheckpointReadError::Database(error)) => {
                        return Err(QueueError::from(error).into());
                    }
                    Err(CheckpointReadError::Rollback(error)) => {
                        return Err(ConversationCutError::Rollback(error));
                    }
                }
                let cut = match checkpoint.boundary {
                    CheckpointBoundary::Helper {..} => return Err(ConversationCutError::NoCheckpoint { source: None }),
                    CheckpointBoundary::Start => RunCut {
                        run_id: checkpoint.run_id,
                        target_position: RUN_START_POSITION.position,
                    },
                    CheckpointBoundary::AfterTurn { last_position, .. } => RunCut {
                        run_id: checkpoint.run_id,
                        target_position: last_position,
                    },
                    CheckpointBoundary::BeforeMessage | CheckpointBoundary::BringBack => {
                        cut_before(&checkpoint)
                    }
                };
                // A later run is cut before its first position, so every message it took goes.
                let later_cuts: Vec<RunCut> = later_run_ids
                    .iter()
                    .map(|&run_id| RunCut {
                        run_id,
                        target_position: RUN_START_POSITION.position,
                    })
                    .collect();
                let cuts: Vec<RunCut> = std::iter::once(cut)
                    .chain(later_cuts.iter().copied())
                    .collect();
                check_rollback(reader, &session_id, &cuts, &check).map_err(
                    |error| match error {
                        RollbackCheckError::TurnOpen { run_id } => {
                            ConversationCutError::TurnOpen { run_id }
                        }
                        RollbackCheckError::CompanionRefused { companion_index } => {
                            ConversationCutError::CompanionRefused { companion_index }
                        }
                        RollbackCheckError::Database(error) => QueueError::from(error).into(),
                    },
                )?;
                // Stops and provider settlement may have changed the live leg since the preview.
                let snapshot = reader.unchecked_transaction().map_err(QueueError::from)?;
                let bound = session_read_bound(&*read_damaged_from_sequence, &session_id, None);
                let (_, binding, owners) = read_cut_source(
                    &snapshot, session_id, bound, cut.run_id, Some(&binding_id),
                )
                    .map_err(QueueError::from)?
                    .ok_or(ConversationCutError::NoLiveBinding)?;
                // The fence opens the binding's run at the point its rollback writes.
                let binding_point = cuts
                    .iter()
                    .find(|reached| reached.run_id == binding.run_id)
                    .map(|reached| reached.target_position)
                    .ok_or(ConversationCutError::NoLiveBinding)?;
                let cut_messages = if checkpoint.boundary == CheckpointBoundary::BeforeMessage {
                    read_cut_messages(
                        reader,
                        &*read_damaged_from_sequence,
                        session_id,
                        &checkpoint,
                        &later_run_ids,
                        &pressed_group,
                    )?
                    .cut_messages
                } else {
                    Vec::new()
                };
                let prompts = if may_restart {
                    let head = SessionEventReads::new(&snapshot, &*read_damaged_from_sequence)
                        .read_head(&session_id)
                        .map_err(QueueError::from)?
                        .ok_or(ConversationCutError::Damaged)?;
                    ActivePrompts::read(&snapshot, session_id, head, &owners)
                        .map_err(|error| match error {
                            ConversationAnchorsReadError::Database(error) => QueueError::from(error).into(),
                            ConversationAnchorsReadError::Log(error) => QueueError::from(error).into(),
                            fault @ (ConversationAnchorsReadError::TurnAttribution(_)
                            | ConversationAnchorsReadError::StoredEvent { .. }
                            | ConversationAnchorsReadError::NotOfItsType { .. }) => {
                                tracing::warn!(%session_id, %fault, "could not read the active prompts before restart");
                                ConversationCutError::Damaged
                            }
                        })?
                } else {
                    ActivePrompts::default()
                };
                Ok(CutReach {
                    cut_messages,
                    cut,
                    later_cuts,
                    binding,
                    binding_point,
                    prompts,
                })
            })
            .await
    }
}

/// The cut of `checkpoint`'s run back to before its message, which an undo to that message and a
/// turn handed back after its provider refused it both write: the run keeps the positions before
/// the message's own.
pub(crate) fn cut_before(checkpoint: &Checkpoint) -> RunCut {
    let point = checkpoint
        .turn
        .position
        .0
        .get()
        .checked_sub(1)
        .and_then(SafeInt::new)
        .map(SourcePosition)
        .expect("a message the person sent sits past its run's start");
    RunCut {
        run_id: checkpoint.run_id,
        target_position: point,
    }
}

impl UndoHold {
    /// Records the person's agreement to restart the provider at the message, given once the
    /// undo's stops cover every command and agent the session runs, or nothing runs: the cut then
    /// restarts the provider where it cannot cut in place.
    pub fn agree_to_restart(&mut self) {
        self.is_restart_agreed = true;
    }

    // Takes the hold for a release, so its drop lets nothing go.
    fn take(mut self) -> (SessionId, ClientUuid, LeadHoldId) {
        self.queue = Weak::new();
        (self.session_id, self.undo_key.clone(), self.hold_id)
    }
}

impl Drop for UndoHold {
    fn drop(&mut self) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let (session_id, undo_key, hold_id) =
            (self.session_id, self.undo_key.clone(), self.hold_id);
        queue.let_go_dropped_hold(session_id, hold_id, move |queue| async move {
            queue
                .let_go_undo_hold(session_id, undo_key, hold_id, None)
                .await
        });
    }
}

// The statements taking up `fork`, which a cut moved the session onto off `source`: the fork as a
// conversation the session left, so the purge reaches it whatever follows, then the fork's binding
// row as `source`'s relaunch with the conversation it left. Fails where the store refuses the
// fork's handle.
fn compose_fork_statements(
    session_id: SessionId,
    source: &RuntimeBinding,
    fork: &ForkedBinding,
) -> Result<Vec<WriteStatement>, RuntimeBindingStoreError> {
    let resume_handle = fork.resume_handle.as_str();
    let mut statements = vec![compose_fork_left_conversation_insert(
        session_id,
        source,
        resume_handle,
    )?];
    statements.extend(compose_relaunch_statements(&RuntimeBindingRelaunch {
        returning_payer: None,
        live_route: LiveRoutePatch::default(),
        predecessor_id: source.id.clone(),
        binding_id: fork.binding_id.clone(),
        resume_handle: resume_handle.to_owned(),
        spawned_version: fork.spawned_version.clone(),
        left_conversations: LeftConversation::of_relaunch(session_id, source, resume_handle)
            .into_iter()
            .collect(),
    })?);
    Ok(statements)
}

impl From<DatabaseReadError> for ConversationCutError {
    fn from(error: DatabaseReadError) -> Self {
        Self::Queue(error.into())
    }
}
