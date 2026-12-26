//! Claude Code's own review of the session's changes with its bundled `code-review` skill, between
//! the `reviewStarted` and `reviewFinished` notices, as the turn of the run the queue admitted or
//! the turn Claude Code starts by itself with a review written for its next turn. The staged set
//! alone is reviewed by a one-turn process apart from the session's own.

use std::future::Future;
use std::sync::Arc;

use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};

use super::{ClaudeReviewProgress, ClaudeSessionControls};
use crate::run::routes::ClaudeBoundRun;
use crate::run::start::claude_session_unavailable;
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::state::LiveClaudeSession;

/// The exact name of Claude Code's bundled review.
pub(crate) const CLAUDE_REVIEW_SKILL_NAME: &str = "code-review";

impl ClaudeSessionControls {
    /// Starts Claude Code's own review of `target` as the turn of the run the queue admitted in
    /// `params`, which ends as the review ends: a turn on the session's process for the working
    /// tree or the branch, and for the staged set a one-turn process in a worktree holding only the
    /// staged changes, which the run's stop ends. Returns once it has started; fails
    /// `ReviewSkillAbsent` when the build lists no such skill, and as the run's start fails.
    pub(crate) async fn start_queued_review(
        self: &Arc<Self>,
        params: &StartRunParams,
        target: SessionReviewTarget,
    ) -> Result<(), DriverError> {
        let opening = &params.opening;
        let session_id = opening.session_id;
        let live = self.run_start.live_session(session_id)?;
        require_review_skill(&live)?;
        if target == SessionReviewTarget::Staged {
            // Only staged review bypasses start_run. Its writer still checks the lead's prompt.
            let original = live.process_identity;
            let live = self.run_start.prepare_opening_model(live, params).await?;
            if live.process_identity != original {
                require_review_skill(&live)?;
            }
            let (_, admission) = live.account.admission().ok_or_else(|| {
                claude_session_unavailable(
                    ClaudeSessionUnavailableReason::ProviderAccountAmbiguous,
                    session_id,
                    Some(params.run_id),
                )
            })?;
            self.run_start.apply_turn_settings(&live, params).await?;
            let run = ClaudeBoundRun {
                run_id: params.run_id,
                binding_id: opening.binding_id.clone(),
            };
            return self
                .start_queued_staged_review(&live, run, admission, params.delivery.clone())
                .await;
        }
        let text = review_text(target);
        self.run_review(
            session_id,
            target,
            self.run_start.start_run(params, &text, &[]),
        )
        .await
    }

    /// Begins the review of `target` that a turn Claude Code started by itself opened with, a
    /// review written for the session's next turn: between its notices, as a queued review's turn.
    pub(super) async fn start_claimed_review(
        &self,
        session_id: SessionId,
        target: SessionReviewTarget,
    ) {
        self.lock()
            .reviews
            .insert(session_id, ClaudeReviewProgress::default());
        self.post_review_started(session_id, target).await;
    }

    // Runs the review's turn start between its notices. The review is held before the turn
    // starts, so a turn that ends at once still finishes it, and its finish waits for its start.
    async fn run_review(
        &self,
        session_id: SessionId,
        target: SessionReviewTarget,
        start: impl Future<Output = Result<(), DriverError>>,
    ) -> Result<(), DriverError> {
        self.lock()
            .reviews
            .insert(session_id, ClaudeReviewProgress::default());
        if let Err(error) = start.await {
            self.lock().reviews.remove(&session_id);
            return Err(error);
        }
        self.post_review_started(session_id, target).await;
        Ok(())
    }

    // Posts the start notice of the review held for the session, then its finish where its turn
    // ended while the start notice went.
    async fn post_review_started(&self, session_id: SessionId, target: SessionReviewTarget) {
        self.post_notice(
            session_id,
            SessionNotice::ReviewStarted { session_id, target },
        )
        .await;
        // The turn may have ended while the start notice went; its finish waited for it.
        let has_ended = {
            let mut tables = self.lock();
            match tables.reviews.get_mut(&session_id) {
                Some(review) if review.has_ended => {
                    tables.reviews.remove(&session_id);
                    true
                }
                Some(review) => {
                    review.is_started_posted = true;
                    false
                }
                None => false,
            }
        };
        if has_ended {
            self.post_notice(session_id, SessionNotice::ReviewFinished { session_id })
                .await;
        }
    }
}

/// Refuses a review on the process `live` runs when its build lists no `code-review` skill, as
/// `ReviewSkillAbsent`.
pub(crate) fn require_review_skill(live: &LiveClaudeSession) -> Result<(), DriverError> {
    if live.commands.builtin(CLAUDE_REVIEW_SKILL_NAME) {
        return Ok(());
    }
    Err(claude_session_unavailable(
        ClaudeSessionUnavailableReason::ReviewSkillAbsent,
        live.session_id,
        None,
    )
    .into())
}

/// The review command for `target`, typed as a person's words: with no words the skill reads the
/// branch's commits ahead of its upstream and every uncommitted change; the working tree alone is
/// named in words.
pub(crate) fn review_text(target: SessionReviewTarget) -> OutboundText {
    let text = match target {
        SessionReviewTarget::Branch => format!("/{CLAUDE_REVIEW_SKILL_NAME}"),
        SessionReviewTarget::WorkingTree | SessionReviewTarget::Staged => {
            format!("/{CLAUDE_REVIEW_SKILL_NAME} the uncommitted changes in the working tree")
        }
    };
    OutboundText {
        text,
        origin: OutboundTextOrigin::HumanText,
    }
}
