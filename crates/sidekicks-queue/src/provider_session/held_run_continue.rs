//! The held lead's continue a relaunch carries: composed from the answers the person gave while
//! the daemon's restart held the session's lead, the lead's own and those of the helpers beneath
//! it, and from each paused run the person continued, each helper beneath it and the lead itself,
//! with only the lead's waiting words. Once no answer is still owed, each answer's continue
//! mark is claimed before the driver is called and given back when the driver fails or defers, or
//! later tells the queue it did not carry the continue, so the next relaunch carries it again.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_approval::service::ApprovalService;
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::question::QuestionId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::idle_sleep::KeptSchedule;
use sidekicks_provider::driver::session_control::LiveRunResume;
use sidekicks_provider::driver::session_control::held_run_continue::{
    ContinueAdmission, ContinueAnswer, ContinueEntry, HeldRunContinue,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::questions::service::QuestionsService;
use sidekicks_session::run::pause::owes_continuation;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio_util::task::TaskTracker;

use crate::provider_session::ProviderSessions;
use crate::provider_session::errors::ProviderSessionError;
use crate::service::RunQueue;

mod settlement;

pub use settlement::HeldContinueMessages;

/// What an orphaned answers' read or write answers, or the error it failed with.
pub type OrphanedAnswerFuture<'a, T> = BoxFuture<'a, Result<T, Box<dyn Error + Send + Sync>>>;

/// An orphaned answer, given while no process held the session, which the held lead's continue
/// owes the run that asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedAnswer<Id> {
    /// The card or question it answers, by which its continue mark is claimed.
    pub id: Id,
    /// The run that asked.
    pub run_id: RunId,
    /// What was asked and answered.
    pub answer: ContinueAnswer,
}

/// Where a session's orphaned answers of one kind are read for its continue and their continue
/// marks claimed: the approval cards' or the questions'.
pub trait OrphanedAnswerSource<Id>: Send + Sync {
    /// The session's answers no continue and no call made again took yet, oldest first. Fails as
    /// the read fails.
    fn owed_continues(
        &self,
        session_id: SessionId,
    ) -> OrphanedAnswerFuture<'_, Vec<OwedAnswer<Id>>>;

    /// Claims `id`'s continue mark: true for the one caller that takes it, false once another
    /// took it. Fails as the claim's write fails.
    fn claim_continue(&self, id: Id) -> OrphanedAnswerFuture<'_, bool>;

    /// Gives `id`'s continue mark back, so the next continue takes it. Fails as the write fails.
    fn release_continue(&self, id: Id) -> OrphanedAnswerFuture<'_, ()>;

    /// Whether `run_id` holds an ask of this kind the person has not answered yet. Fails as the
    /// read fails.
    fn has_open_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool>;

    /// Whether the person can answer an ask before the held run resumes.
    /// Sources without queued asks expose every open ask immediately.
    fn has_answerable_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool> {
        self.has_open_ask(run_id)
    }
}

/// The lead's own input and the queue reservations held until recovery.
/// Helper messages stay on their original runs for direct delivery.
#[derive(Default)]
pub(crate) struct KeptInput {
    /// Only messages addressed to the lead can contribute text or attachments.
    pub(crate) lead_words: Option<String>,
    /// The exact messages reserved by each paused run.
    pub(crate) reservations: HashMap<RunId, Vec<QueueItemId>>,
}

/// Settle the queue reservations under the session's transition lock.
pub(crate) trait KeptMessages: Send + Sync {
    /// Admit the lead's own messages once its provider carried the continue.
    fn deliver_carried(
        &self,
        run_id: RunId,
        message_ids: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Return unsent messages to the helper's ordinary delivery path.
    fn release_helper(&self, run_id: RunId, message_ids: &[QueueItemId]);
}

/// The queue and rollback state for one attempt to resume the held lead.
pub(crate) struct ContinuedWords<'a> {
    /// The wait this request provisionally ended before resuming the lead.
    pub(crate) trigger: Option<(RunId, RunStateEntry)>,
    /// The same rollback is used for a prompt refusal and a late one.
    pub(crate) waits: OnceLock<Vec<ContinuedWait>>,
    /// The exact attempt whose timeout this request can report.
    pub(crate) hand: OnceLock<RuntimeBindingId>,
    /// Read under the transition lock after identifying the actual lead.
    pub(crate) kept: Box<dyn Fn(RunId) -> OrphanedAnswerFuture<'a, KeptInput> + Send + Sync + 'a>,
    /// Admit the lead's messages and release helpers' reservations.
    pub(crate) messages: &'a dyn KeptMessages,
}

/// Only this revision of a provisionally resumed run can return to its wait.
#[derive(Clone)]
pub(crate) struct ContinuedWait {
    /// The lead or helper whose wait was lifted.
    pub(crate) run_id: RunId,
    /// The state to restore if the provider did not take the answers.
    pub(crate) waiting: RunStateEntry,
    /// The resumed revision that can still return to this wait.
    pub(crate) version: i64,
}

// One continue mark a relaunch claimed.
#[derive(Clone, Copy, Debug)]
pub(super) enum ClaimedMark {
    Approval(ApprovalRequestId),
    Question(QuestionId),
}

/// A held answer stays under its original hand through dispatch and late delivery.
#[derive(Default)]
pub(crate) struct ContinueHands {
    handed: Mutex<HashMap<RuntimeBindingId, HandedContinue>>,
    /// The same listener receives late evidence and abandoned submissions.
    pub(crate) listener: OnceLock<Arc<ContinueGivenBack>>,
    delivered: Mutex<HashMap<SessionId, HashMap<RunId, i64>>>,
    backlog: ReleaseBacklog,
    /// The queue waits for outstanding writes at shutdown.
    pub(crate) writes: TaskTracker,
}

impl ContinueHands {
    /// A transfer must wait for both the provider receipt and any release still owed.
    pub(super) fn is_pending(&self, session_id: SessionId) -> bool {
        lock(&self.handed)
            .values()
            .any(|held| held.session_id == session_id)
            || lock(&self.backlog).contains_key(&session_id)
    }

    /// Closing a session ends any remaining wait for a provider receipt.
    pub(super) fn forget(&self, session_id: SessionId) {
        lock(&self.handed).retain(|_, held| held.session_id != session_id);
        lock(&self.backlog).remove(&session_id);
        lock(&self.delivered).remove(&session_id);
    }
}

/// Marks whose previous release was interrupted or could not be persisted.
pub(super) type ReleaseBacklog = Arc<Mutex<HashMap<SessionId, Vec<ClaimedMark>>>>;

/// Before dispatch an abandoned claim is safe to release. After dispatch only
/// an exact refusal can put it back here.
#[derive(Default)]
pub(super) struct PendingMarks {
    owner: Option<(SessionId, ReleaseBacklog)>,
    marks: Vec<ClaimedMark>,
}

impl Drop for PendingMarks {
    fn drop(&mut self) {
        if !self.marks.is_empty()
            && let Some((session, backlog)) = &self.owner
        {
            lock(backlog)
                .entry(*session)
                .or_default()
                .append(&mut self.marks);
        }
    }
}

/// The continue a relaunch claimed for the held lead, the marks it claimed, the runs waiting on
/// the person, every ask of theirs answered, that it continues, each beside the wait it leaves,
/// and the queue reservations to settle when the provider confirms the resume.
#[derive(Default)]
pub(super) struct ClaimedContinue {
    pub(super) held_run_continue: Option<HeldRunContinue>,
    pub(super) claims: PendingMarks,
    waits: Vec<ContinuedWait>,
    pub(super) answered_runs: Vec<(RunId, RunState, i64)>,
    pub(super) continued_messages: Vec<(RunId, Vec<QueueItemId>)>,
}

// The marks of the continue a relaunch handed its driver for the lead `lead_run_id`, kept until
// the driver's answer settles them or the driver gives the continue back.
pub(super) struct HandedContinue {
    pub(super) session_id: SessionId,
    lead_run_id: RunId,
    claims: Vec<ClaimedMark>,
    waits: Vec<ContinuedWait>,
    taken: bool,
    admission: Option<ContinueAdmission>,
    answered_runs: Vec<(RunId, RunState, i64)>,
    continued_messages: Vec<(RunId, Vec<QueueItemId>)>,
}

/// Late evidence for a hand, serialized with the relaunch that submitted it.
pub(crate) struct ContinueGivenBack {
    /// The queue owns the preserved messages as well as the run transitions.
    pub(crate) queue: Weak<RunQueue>,
    /// The queue's tracked release tasks, which each give-back runs on.
    pub(crate) releases: TaskTracker,
}

// The continue marks a give-back left claimed, each with why, so the next relaunch does not carry
// their answers until they are given back.
#[derive(Debug)]
struct UnreleasedMarks(Vec<(ClaimedMark, Box<dyn Error + Send + Sync>)>);

impl ProviderSessions {
    fn pending_marks(&self, session_id: SessionId, marks: Vec<ClaimedMark>) -> PendingMarks {
        PendingMarks {
            owner: Some((session_id, Arc::clone(&self.continues.backlog))),
            marks,
        }
    }

    // The continue `live_runs`' lead is owed, every answer's mark claimed for this relaunch: none
    // where no lead starts, runs or waits, the lead is still held on the person, or nothing is owed
    // it. A run owed an answer with no more asks the person can answer counts as running.
    // A queued question can open only after that run resumes. A claimed continue marks it
    // running in `live_runs`. An answer outside the lead and its helpers is left out, as is one another
    // relaunch claimed first; a failed claim gives back the marks claimed before it. Given
    // `continued_words`, each paused run the person continued while the lead was held, each helper
    // beneath it and then the lead itself (running, no turn open, its newest turn end the cut or
    // its messages kept), is owed too. Only the lead receives queued words here.
    pub(super) async fn claim_held_run_continue(
        &self,
        session_id: SessionId,
        live_runs: &mut [LiveRunResume],
        kept_schedules: &[KeptSchedule],
        continued_words: Option<&ContinuedWords<'_>>,
    ) -> Result<ClaimedContinue, ProviderSessionError> {
        let prior = lock(&self.continues.backlog)
            .remove(&session_id)
            .unwrap_or_default();
        self.release_marks(self.pending_marks(session_id, prior))
            .await
            .map_err(|cause| ProviderSessionError::OrphanedAnswers { session_id, cause })?;
        let may_continue = |run: &LiveRunResume| {
            run.is_lead()
                && !run.is_stopping
                && matches!(
                    run.run_state,
                    RunState::Starting
                        | RunState::Running
                        | RunState::WaitingForApproval
                        | RunState::WaitingForInput
                )
        };
        let Some(lead) = live_runs.iter().find(|run| may_continue(run)) else {
            return Ok(ClaimedContinue::default());
        };
        if self
            .settle_prior_continue(
                session_id,
                lead.run_id,
                continued_words.map(|words| words.messages),
            )
            .await
            .map_err(|cause| ProviderSessionError::AfterCarriedContinue {
                session_id,
                failed: Box::new(ProviderSessionError::OrphanedAnswers { session_id, cause }),
            })?
        {
            return Ok(ClaimedContinue::default());
        }
        let orphaned_answers = |cause| ProviderSessionError::OrphanedAnswers { session_id, cause };
        let approvals = self
            .deps
            .orphaned_approvals
            .owed_continues(session_id)
            .await
            .map_err(orphaned_answers)?;
        let questions = self
            .deps
            .orphaned_questions
            .owed_continues(session_id)
            .await
            .map_err(orphaned_answers)?;
        let owed_run_ids: HashSet<RunId> = approvals
            .iter()
            .map(|owed| owed.run_id)
            .chain(questions.iter().map(|owed| owed.run_id))
            .collect();
        let mut continued_runs = live_runs.to_vec();
        let mut answered_runs = Vec::new();
        for run in &mut continued_runs {
            if run.independent_owner.is_none()
                && !run.is_stopping
                && matches!(
                    run.run_state,
                    RunState::WaitingForApproval | RunState::WaitingForInput
                )
                && owed_run_ids.contains(&run.run_id)
                && !self
                    .deps
                    .orphaned_approvals
                    .has_answerable_ask(run.run_id)
                    .await
                    .map_err(orphaned_answers)?
                && !self
                    .deps
                    .orphaned_questions
                    .has_answerable_ask(run.run_id)
                    .await
                    .map_err(orphaned_answers)?
            {
                answered_runs.push((run.run_id, run.run_state));
                run.run_state = RunState::Running;
            }
        }
        let Some(lead) = continued_runs.iter().find(|run| {
            run.is_lead()
                && !run.is_stopping
                && matches!(run.run_state, RunState::Starting | RunState::Running)
                && !run.is_held(&continued_runs)
        }) else {
            return Ok(ClaimedContinue::default());
        };
        let owed = approvals
            .into_iter()
            .map(|owed| (ClaimedMark::Approval(owed.id), owed.run_id, owed.answer))
            .chain(
                questions
                    .into_iter()
                    .map(|owed| (ClaimedMark::Question(owed.id), owed.run_id, owed.answer)),
            );
        let mut entries = Vec::new();
        let mut claims = self.pending_marks(session_id, Vec::new());
        for (mark, run_id, answer) in owed {
            // The lead's own answer, or a helper's beneath it; a workflow step's or another
            // agent's run beneath it is no helper the lead can continue.
            let subagent_id = if run_id == lead.run_id {
                None
            } else {
                let Some(helper) = continued_runs.iter().find(|run| {
                    run.run_id == run_id
                        && !run.is_stopping
                        && run.subagent_id.is_some()
                        && lead.is_above(run, &continued_runs)
                }) else {
                    continue;
                };
                helper.subagent_id.clone()
            };
            match self.claim_mark(session_id, mark).await {
                Ok(mut claimed) if !claimed.marks.is_empty() => {
                    claims.marks.append(&mut claimed.marks);
                }
                Ok(_) => {
                    // A sibling or a repeated call won a claim. Never mark a
                    // whole waiting group running on a partial set of answers.
                    self.release_marks(claims).await.map_err(orphaned_answers)?;
                    return Ok(ClaimedContinue::default());
                }
                Err(cause) => {
                    let failed = ProviderSessionError::OrphanedAnswers { session_id, cause };
                    return Err(self.release_marks_after(session_id, claims, failed).await);
                }
            }
            entries.push(ContinueEntry {
                run_id,
                subagent_id,
                answer,
            });
        }
        let mut continued_messages = Vec::new();
        if let Some(continued_words) = continued_words {
            // Another helper may have delivered these words while we waited
            // for the session transition. Read them only once we hold it.
            let mut kept = (continued_words.kept)(lead.run_id)
                .await
                .map_err(orphaned_answers)?;
            let continued = match self
                .continued_paused_runs(session_id, lead, &continued_runs, &answered_runs, &kept)
                .await
            {
                Ok(runs) => runs,
                Err(failed) => {
                    return Err(self.release_marks_after(session_id, claims, failed).await);
                }
            };
            for (run_id, subagent_id) in continued {
                if let Some(ids) = kept.reservations.remove(&run_id) {
                    continued_messages.push((run_id, ids));
                }
                let words = if run_id == lead.run_id {
                    kept.lead_words.take()
                } else {
                    None
                };
                entries.push(ContinueEntry {
                    run_id,
                    subagent_id,
                    answer: ContinueAnswer::Continued { words },
                });
            }
        }
        if entries.is_empty() {
            return Ok(ClaimedContinue {
                claims,
                ..ClaimedContinue::default()
            });
        }
        answered_runs.retain(|(id, _)| entries.iter().any(|entry| entry.run_id == *id));
        let mut provisional = HashMap::new();
        if let Some(words) = continued_words {
            for entry in &entries {
                if matches!(entry.answer, ContinueAnswer::Continued { .. }) {
                    provisional.insert(entry.run_id, RunStateEntry::Paused);
                }
            }
            if let Some((trigger, waiting)) = &words.trigger
                && entries.iter().any(|entry| entry.run_id == *trigger)
            {
                provisional.insert(*trigger, waiting.clone());
            }
        }
        let (waits, answered_runs) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let reader = RunStateReader::new(reader);
                let mut waits = Vec::new();
                let mut answered = Vec::new();
                for (run_id, waiting) in provisional {
                    if let Some(run) = reader.read_run(&run_id)?
                        && run.session_id == session_id
                        && run.state == RunState::Running
                    {
                        waits.push(ContinuedWait {
                            run_id,
                            waiting,
                            version: run.version,
                        });
                    }
                }
                for (run_id, waiting) in answered_runs {
                    if let Some(run) = reader.read_run(&run_id)?
                        && run.session_id == session_id
                        && run.state == waiting
                    {
                        answered.push((run_id, waiting, run.version));
                    }
                }
                Ok::<_, ProviderSessionError>((waits, answered))
            })
            .await?;
        if let Some(words) = continued_words {
            words.waits.get_or_init(|| waits.clone());
        }
        for run in live_runs.iter_mut() {
            if answered_runs
                .iter()
                .any(|(run_id, _, _)| *run_id == run.run_id)
            {
                run.run_state = RunState::Running;
            }
        }
        Ok(ClaimedContinue {
            held_run_continue: Some(HeldRunContinue::new(
                lead.run_id,
                entries,
                kept_schedules,
                Timestamp::now(),
            )),
            claims,
            waits,
            answered_runs,
            continued_messages,
        })
    }

    // Each paused run the person continued while the restart held `lead`, the lead itself or a
    // helper beneath it, with its helper's id, `None` for the lead, which comes last: running with
    // no turn open and no answer of `answered_runs` carrying it on, and owed the continue, its
    // newest turn end the restart's cut or its waiting messages kept in `kept`. Fails as the read
    // fails.
    async fn continued_paused_runs(
        &self,
        session_id: SessionId,
        lead: &LiveRunResume,
        live_runs: &[LiveRunResume],
        answered_runs: &[(RunId, RunState)],
        kept: &KeptInput,
    ) -> Result<Vec<(RunId, Option<SubagentId>)>, ProviderSessionError> {
        let mut candidates: Vec<(RunId, Option<SubagentId>, bool)> = live_runs
            .iter()
            .filter(|run| {
                !run.is_stopping
                    && run.run_state == RunState::Running
                    && run.open_turns.is_empty()
                    && !answered_runs
                        .iter()
                        .any(|(run_id, _)| *run_id == run.run_id)
            })
            .filter_map(|run| {
                let subagent_id = if run.run_id == lead.run_id {
                    None
                } else if lead.is_above(run, live_runs) {
                    Some(run.subagent_id.clone()?)
                } else {
                    return None;
                };
                Some((
                    run.run_id,
                    subagent_id,
                    kept.reservations.contains_key(&run.run_id),
                ))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // Name resumed helpers before the lead's own input.
        candidates.sort_by_key(|(_, subagent_id, _)| subagent_id.is_none());
        let delivered = lock(&self.continues.delivered)
            .get(&session_id)
            .cloned()
            .unwrap_or_default();
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut continued = Vec::new();
                for (run_id, subagent_id, is_kept) in candidates {
                    if let Some(version) = delivered.get(&run_id)
                        && RunStateReader::new(reader)
                            .read_run(&run_id)?
                            .is_some_and(|run| run.version == *version)
                    {
                        continue;
                    }
                    if is_kept || owes_continuation(reader, &run_id)? {
                        continued.push((run_id, subagent_id));
                    }
                }
                Ok::<_, ProviderSessionError>(continued)
            })
            .await
    }

    /// The lead of `session_id` a person's continue moved to `running` while the restart held it:
    /// a live lead read `running` with no turn open and no stop, or `None` with none. Read only
    /// while no process holds the session, where no other lead reads so. Fails as the read fails.
    pub(crate) async fn read_held_continued_lead(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RunId>, ProviderSessionError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let live_runs = RunStateReader::new(reader).list_live_run_resumes(&session_id)?;
                Ok::<_, ProviderSessionError>(
                    live_runs
                        .iter()
                        .find(|run| {
                            run.is_lead()
                                && !run.is_stopping
                                && run.run_state == RunState::Running
                                && run.open_turns.is_empty()
                        })
                        .map(|run| run.run_id),
                )
            })
            .await
    }

    /// Whether `run_id` waits on an ask of its own the person has not answered, a card or a
    /// question; a helper's ask beneath it is the helper's. Fails as either read fails.
    pub(crate) async fn has_open_ask(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<bool, ProviderSessionError> {
        let orphaned_answers = |cause| ProviderSessionError::OrphanedAnswers { session_id, cause };
        Ok(self
            .deps
            .orphaned_approvals
            .has_open_ask(run_id)
            .await
            .map_err(orphaned_answers)?
            || self
                .deps
                .orphaned_questions
                .has_open_ask(run_id)
                .await
                .map_err(orphaned_answers)?)
    }

    // Gives back every mark of `claims` after `failed` ended its relaunch, answering `failed`, or
    // both where a mark could not be given back.
    pub(super) async fn release_marks_after(
        &self,
        session_id: SessionId,
        claims: PendingMarks,
        failed: ProviderSessionError,
    ) -> ProviderSessionError {
        match self.release_marks(claims).await {
            Ok(()) => failed,
            Err(released) => ProviderSessionError::ContinueNotReleased {
                session_id,
                failed: Box::new(failed),
                released,
            },
        }
    }

    // Finish each write even if the caller leaves. Failed marks stay in the
    // backlog and are retried before the next claim for the same session.
    pub(super) async fn release_marks(
        &self,
        mut claims: PendingMarks,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if claims.marks.is_empty() {
            return Ok(());
        }
        let approvals = Arc::clone(&self.deps.orphaned_approvals);
        let questions = Arc::clone(&self.deps.orphaned_questions);
        let unreleased = self
            .continues
            .writes
            .spawn(async move {
                let mut failed = Vec::new();
                let mut index = 0;
                while let Some(&mark) = claims.marks.get(index) {
                    let released = match mark {
                        ClaimedMark::Approval(id) => approvals.release_continue(id).await,
                        ClaimedMark::Question(id) => questions.release_continue(id).await,
                    };
                    if let Err(error) = released {
                        failed.push((mark, error));
                        index += 1;
                    } else {
                        claims.marks.swap_remove(index);
                    }
                }
                drop(claims);
                failed
            })
            .await?;
        if unreleased.is_empty() {
            Ok(())
        } else {
            Err(Box::new(UnreleasedMarks(unreleased)))
        }
    }

    // If cancellation wins during persistence, dropping the task's successful
    // result still records the mark as due for release.
    async fn claim_mark(
        &self,
        session_id: SessionId,
        mark: ClaimedMark,
    ) -> Result<PendingMarks, Box<dyn Error + Send + Sync>> {
        let approvals = Arc::clone(&self.deps.orphaned_approvals);
        let questions = Arc::clone(&self.deps.orphaned_questions);
        let mut pending = self.pending_marks(session_id, Vec::new());
        self.continues
            .writes
            .spawn(async move {
                let claimed = match mark {
                    ClaimedMark::Approval(id) => approvals.claim_continue(id).await?,
                    ClaimedMark::Question(id) => questions.claim_continue(id).await?,
                };
                if claimed {
                    pending.marks.push(mark);
                }
                Ok(pending)
            })
            .await?
    }
}

impl OrphanedAnswerSource<ApprovalRequestId> for ApprovalService {
    fn owed_continues(
        &self,
        session_id: SessionId,
    ) -> OrphanedAnswerFuture<'_, Vec<OwedAnswer<ApprovalRequestId>>> {
        async move {
            let owed = self.orphaned_answers().owed_continues(session_id).await?;
            Ok(owed
                .into_iter()
                .map(|card| OwedAnswer {
                    id: card.approval_request_id,
                    run_id: card.run_id,
                    answer: ContinueAnswer::Approval {
                        approval_request_id: card.approval_request_id,
                        subject: card.subject.as_str().to_owned(),
                        tool_name: card
                            .tool_name
                            .map(|tool_name| tool_name.as_str().to_owned()),
                        decision: card.decision,
                        decline_reason: card
                            .decline_reason
                            .map(|reason| reason.as_str().to_owned()),
                        edited_action: card.edited_action.map(|edited| edited.as_str().to_owned()),
                    },
                })
                .collect())
        }
        .boxed()
    }

    fn claim_continue(&self, id: ApprovalRequestId) -> OrphanedAnswerFuture<'_, bool> {
        async move { Ok(self.orphaned_answers().claim_continue(id).await?) }.boxed()
    }

    fn release_continue(&self, id: ApprovalRequestId) -> OrphanedAnswerFuture<'_, ()> {
        async move { Ok(self.orphaned_answers().release_continue(id).await?) }.boxed()
    }

    fn has_open_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool> {
        async move { Ok(self.has_pending_ask(run_id).await?) }.boxed()
    }
}

impl OrphanedAnswerSource<QuestionId> for QuestionsService {
    fn owed_continues(
        &self,
        session_id: SessionId,
    ) -> OrphanedAnswerFuture<'_, Vec<OwedAnswer<QuestionId>>> {
        async move {
            let owed = QuestionsService::owed_continues(self, session_id).await?;
            Ok(owed
                .into_iter()
                .map(|orphaned| OwedAnswer {
                    id: orphaned.question_id,
                    run_id: orphaned.run_id,
                    answer: ContinueAnswer::Question {
                        question_id: orphaned.question_id,
                        question: orphaned.question,
                        answer: orphaned.answer,
                    },
                })
                .collect())
        }
        .boxed()
    }

    fn claim_continue(&self, id: QuestionId) -> OrphanedAnswerFuture<'_, bool> {
        async move { Ok(QuestionsService::claim_continue(self, id).await?) }.boxed()
    }

    fn release_continue(&self, id: QuestionId) -> OrphanedAnswerFuture<'_, ()> {
        async move { Ok(QuestionsService::release_continue(self, id).await?) }.boxed()
    }

    fn has_open_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool> {
        async move { Ok(self.has_open_question(run_id).await?) }.boxed()
    }

    fn has_answerable_ask(&self, run_id: RunId) -> OrphanedAnswerFuture<'_, bool> {
        async move { Ok(self.has_answerable_question(run_id).await?) }.boxed()
    }
}

impl fmt::Display for UnreleasedMarks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("continue marks could not be given back:")?;
        for (mark, error) in &self.0 {
            match mark {
                ClaimedMark::Approval(id) => write!(formatter, " approval {id} ({error});")?,
                ClaimedMark::Question(id) => write!(formatter, " question {id} ({error});")?,
            }
        }
        Ok(())
    }
}

impl Error for UnreleasedMarks {}
