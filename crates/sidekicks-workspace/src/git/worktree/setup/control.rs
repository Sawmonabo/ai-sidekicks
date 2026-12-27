//! Stop and resume the setup attempt shown on the working line.

use notify::Watcher;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_contracts::worktree::setup::{
    WorktreeSetupAttemptId, WorktreeSetupStage, WorktreeSetupState, WorktreeSetupStatus,
    WorktreeSetupStepState,
};
use sidekicks_std::error_description::describe_error;

use super::steps::{CardStep, StepAction, StepFailure, keep_succeeded_steps};
use super::{
    Card, REMOVAL_END_GRACE, WorktreeSetupError, WorktreeSetupRunner, end_all, new_attempt,
    not_found, tree_key_of,
};

// What a retry runs: the failed warm step, at its index, alone, or the project's steps read again
// first, as that read answered once it ran.
enum RetryStart<Read> {
    Warm { failed: usize },
    ReadAgain(Read),
}

impl Card {
    fn can_retry(&self, attempt_id: WorktreeSetupAttemptId) -> bool {
        !self.preparing
            && self.attempt_id == attempt_id
            && matches!(
                self.state,
                WorktreeSetupState::Failed | WorktreeSetupState::Canceled
            )
    }
}

impl<W: Watcher + Send + 'static> WorktreeSetupRunner<W> {
    /// End only this attempt's active process tree and admit no further steps.
    /// Git creation and copies already in flight settle before the next step
    /// is marked canceled. A stale press has no effect on a new attempt.
    pub async fn cancel(
        &self,
        worktree_id: WorktreeId,
        attempt_id: WorktreeSetupAttemptId,
    ) -> Result<(), WorktreeSetupError> {
        let running = {
            let mut state = self.shared.lock();
            let card = state.require_card(&worktree_id)?;
            if card.attempt_id != attempt_id
                || !matches!(
                    card.state,
                    WorktreeSetupState::Running | WorktreeSetupState::Canceling
                )
            {
                return Ok(());
            }
            card.state = WorktreeSetupState::Canceling;
            card.emit(worktree_id);
            card.running_command.clone()
        };
        if let Some(command) = running {
            end_all(&[command], StepFailure::Canceled, REMOVAL_END_GRACE).await?;
        }
        Ok(())
    }

    /// Runs the failed or canceled step again with the project's steps as now saved, then the steps after it,
    /// and answers the card as it ends. The steps are matched by what they do, not their place, so
    /// an edited list resumes at its first step that has not succeeded; a failed warm step runs
    /// again alone. A card that is running or did not fail is answered as it stands, and one whose
    /// project's steps cannot be read again is answered failed at its read, its succeeded steps
    /// kept for the next read that succeeds. Fails with
    /// `worktree.notFound` when the tree has no card, and `TreeNeverMade` when its tree was never
    /// made.
    pub async fn retry(
        &self,
        worktree_id: WorktreeId,
        attempt_id: WorktreeSetupAttemptId,
    ) -> Result<WorktreeSetupStatus, WorktreeSetupError> {
        let (retry, card_id, made) = {
            let mut state = self.shared.lock();
            let card = state.require_card(&worktree_id)?;
            let failed = card.steps.iter().position(|entry| {
                matches!(
                    entry.step.state,
                    WorktreeSetupStepState::Failed | WorktreeSetupStepState::Canceled
                )
            });
            let Some(failed) = failed.filter(|_| card.can_retry(attempt_id)) else {
                return Ok(card.status(worktree_id));
            };
            let Some(made) = card.made.clone() else {
                return Err(WorktreeSetupError::TreeNeverMade);
            };
            let retry = match card.steps[failed].action {
                StepAction::MakeTree => return Err(WorktreeSetupError::TreeNeverMade),
                // The project's steps all succeeded, so they are not read again.
                StepAction::Warm => RetryStart::Warm { failed },
                StepAction::ReadProjectSteps
                | StepAction::Copy { .. }
                | StepAction::Command { .. } => RetryStart::ReadAgain(()),
            };
            (retry, card.id, made)
        };
        let tree_key =
            tree_key_of(&self.shared.deps.git, made.place.as_ref(), &made.tree_path).await;
        // The person may have fixed the step since, so the project's steps are read again.
        let retry = match retry {
            RetryStart::Warm { failed } => RetryStart::Warm { failed },
            RetryStart::ReadAgain(()) => {
                RetryStart::ReadAgain(self.read_project_steps(&worktree_id).await)
            }
        };
        let run = 'run: {
            let mut state = self.shared.lock();
            let is_closing = state.closing_folders.is_held_within(&tree_key);
            let Some(card) = state.held_card(&worktree_id, card_id) else {
                return Err(not_found(worktree_id));
            };
            // A tree whose removal is under way is as good as retired; every retry's run starts
            // only past this check.
            if is_closing {
                return Err(not_found(worktree_id));
            }
            if !card.can_retry(attempt_id) {
                return Ok(card.status(worktree_id));
            }
            // Consume this press under the same lock that admits the run, even
            // when reading an updated recipe fails before the first step.
            card.attempt_id = new_attempt();
            let read_again = match retry {
                RetryStart::Warm { failed } => {
                    break 'run self.shared.start_run(&mut state, worktree_id, made, failed);
                }
                RetryStart::ReadAgain(Ok(read_again)) => read_again,
                RetryStart::ReadAgain(Err(error)) => {
                    // The card stands failed at its read, as when the first read fails; the steps
                    // that succeeded wait off the card for the next read.
                    let succeeded = card.steps.drain(1..).filter(|entry| {
                        entry.step.stage == WorktreeSetupStage::ProjectSteps
                            && entry.step.state == WorktreeSetupStepState::Succeeded
                    });
                    card.succeeded_unshown.extend(succeeded);
                    card.steps
                        .push(CardStep::project_steps_unread(&describe_error(&error)));
                    card.state = WorktreeSetupState::Failed;
                    card.emit(worktree_id);
                    return Ok(card.status(worktree_id));
                }
            };
            let current: Vec<CardStep> = card
                .succeeded_unshown
                .drain(..)
                .chain(card.steps.iter().cloned())
                .collect();
            let (kept, kept_count) = keep_succeeded_steps(&current, read_again);
            let make_tree = card.steps[0].clone();
            card.steps = std::iter::once(make_tree)
                .chain(kept)
                .chain(std::iter::once(CardStep::warm()))
                .collect();
            self.shared
                .start_run(&mut state, worktree_id, made, 1 + kept_count)
        };
        run.await.map_err(WorktreeSetupError::RunEnded)
    }
}
